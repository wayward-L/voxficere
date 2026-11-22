// SPDX-License-Identifier: AGPL-3.0-or-later
//! 控制通道的协议层（JSONL 双工）。
//!
//! 本文件只做协议编解码与「一行请求 → 一行响应」的纯函数；socket 监听在
//! `server.rs`（`$XDG_RUNTIME_DIR/voxficere/control.sock`，权限 0600，ADR-0021）。
//!
//! 协议形状（见 `docs/architecture.md`，实现见 ADR-0021）：
//!
//! ```jsonc
//! {"id":"dsp.set_effect","params":{"effect":"bass","value":6.5},"seq":1}
//! {"seq":1,"ok":true,"result":{"effect":"bass","value":6.5,"revision":1}}
//! {"seq":1,"ok":false,"error":{"code":"rejected","message":"..."}}
//! ```
//!
//! 三条设计约束：
//! - **一行一个 JSON**：请求、响应、事件都是独立的行，靠换行分帧，不做长度前缀；
//!   所以上层（`server.rs`）对空行直接跳过，对非空行逐个处理。
//! - **请求的 `seq` 由客户端自己发号**，服务端只负责原样带回；它用于把响应与请求配对，
//!   和引擎状态的 `revision` 是两回事（后者在 `result.revision` 或 `app.status` 里）。
//! - **协议层永不 panic**：所有解析/序列化失败都变成结构化错误响应，见 [`handle_line`]。
//!
//! 这个 crate 只依赖 `engine`：协议不知道 socket、不知道线程，纯函数好测；
//! socket 监听在 `server.rs`，客户端在 `client.rs`，MCP（stdio 上的 JSON-RPC）
//! 在 `mcp.rs`——它只是把工具调用转成同一条命令，不引入第二种引擎访问方式
//! （ADR-0037）。

pub mod client;
pub mod mcp;
pub mod server;
pub use client::{ClientError, ControlClient};
pub use server::ControlServer;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use voxficere_engine::{CommandError, Engine};

/// 一行请求。
///
/// 反序列化规则（`deny_unknown_fields`）：多出来的字段直接判为协议错误，而不是静默
/// 忽略——静默忽略会让人以为参数生效了（配置文件那边同理，ADR-0027）。缺省时
/// `params` 为 `null`（引擎对 `app.status` 之类的无参命令可以照常处理），`seq` 为 0。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Request {
    /// 命令 id，例如 `dsp.set_effect`。
    pub id: String,
    /// 参数（缺省为 `null`）。
    #[serde(default)]
    pub params: Value,
    /// 客户端自己的序号，响应原样带回。
    ///
    /// 0 表示「不关心配对」；客户端实现里每发一条自增一次（`ControlClient::call`）。
    #[serde(default)]
    pub seq: u64,
}

impl Request {
    /// 构造一条命令请求。
    ///
    /// `seq` 固定为 0；需要配对时由调用方自己改，或直接用 [`client::ControlClient`]
    /// （它负责发号与匹配）。
    pub fn new(id: impl Into<String>, params: Value) -> Self {
        Self {
            id: id.into(),
            params,
            seq: 0,
        }
    }
}

/// 一行响应。
///
/// `ok == true` 时只有 `result`，`ok == false` 时只有 `error`；另一个字段用
/// `skip_serializing_if` 省掉，所以线上不会出现 `"result":null`。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Response {
    /// 请求里的序号。
    pub seq: u64,
    /// 是否成功。
    pub ok: bool,
    /// 成功时的返回值。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result: Option<Value>,
    /// 失败时的错误。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<ErrorBody>,
}

/// 错误体。
///
/// `code` 来自 [`CommandError::code`]，是稳定的机器可读枚举（`unknown_command`、
/// `invalid_params`、`rejected`、`invalid_state`、`unknown_effect`，外加协议层的
/// `bad_request`/`internal`）；`message` 只给人看，客户端不应解析它。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ErrorBody {
    /// 稳定错误码。
    pub code: String,
    /// 人类可读说明。
    pub message: String,
}

/// 处理一行输入，返回一行响应（含换行）。
///
/// 任何输入都不会 panic：解析失败就是一条 `bad_request` 响应。`handle_line` 是服务端
/// 每个连接的处理单元，`--command` 一次性路径也直接复用它，因此这里必须保证：
/// - 坏 JSON、空对象、字段类型不对 → `bad_request`（`seq` 只能是 0，因为读不出请求的
///   `seq`）；
/// - 命令 id 不认识 → `unknown_command`；参数不对 → `invalid_params`/`rejected` 等，
///   全部由 [`Engine::execute`] 给出；
/// - 响应一定以 `\n` 结尾，调用方可以逐行写回而不用自己补换行。
///
/// 序列化理论上有失败分支（`Value` 里不可能有非法 float，但类型上必须覆盖）：
/// 真失败时给一个最保守的合法响应，绝不让 `unwrap` 把服务端线程带崩。
pub fn handle_line(engine: &mut Engine, line: &str) -> String {
    let response = match serde_json::from_str::<Request>(line) {
        Ok(request) => dispatch(engine, request),
        Err(error) => Response {
            seq: 0,
            ok: false,
            result: None,
            error: Some(ErrorBody {
                code: "bad_request".to_owned(),
                message: error.to_string(),
            }),
        },
    };
    let mut out = serde_json::to_string(&response).unwrap_or_else(|_| {
        // 连错误体都序列化失败时给一个最保守的合法响应（不会发生，但类型上必须覆盖）。
        json!({"seq": 0, "ok": false, "error": {"code": "internal", "message": "serialize failed"}})
            .to_string()
    });
    out.push('\n');
    out
}

/// 把一条已解析的请求交给引擎，并包成响应。
///
/// 这里只做「成功/失败」的翻译：引擎的 `Result<Value, CommandError>` 变成
/// `Response`；`seq` 原样保留，哪怕命令失败也要带回去，否则客户端无法结束等待。
fn dispatch(engine: &mut Engine, request: Request) -> Response {
    match engine.execute(&request.id, request.params) {
        Ok(result) => Response {
            seq: request.seq,
            ok: true,
            result: Some(result),
            error: None,
        },
        Err(error) => Response {
            seq: request.seq,
            ok: false,
            result: None,
            error: Some(error_body(&error)),
        },
    }
}

/// 把引擎错误翻译成协议错误体。
///
/// 只暴露稳定错误码与消息文本，不把 `CommandError` 的枚举形状泄露到线上协议里，
/// 这样引擎以后加错误变体不会破坏客户端。
fn error_body(error: &CommandError) -> ErrorBody {
    ErrorBody {
        code: error.code().to_owned(),
        message: error.to_string(),
    }
}

/// 事件推送（单向）。
///
/// 服务端在变更类命令成功后向所有连接广播；事件没有 `ok`/`seq`，客户端靠 `event`
/// 字段与响应区分（见 `client.rs` 的读线程）。只读命令（`app.status`、
/// `stream.status`、`device.list`）不广播。
///
/// 注意两种 payload 形态并存的历史事实：`server::broadcast` 实际发的是
/// `{"event":"state.changed","params":{"command":"<命令 id>"}}`；而
/// [`Event::state_changed`] 构造的是 `{"revision": n}`。客户端只按事件名分发、把
/// `params` 原样交给上层，所以两种都能收；需要按 revision 增量刷新的订阅者再用后者。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Event {
    /// 事件名，例如 `state.changed`。
    pub event: String,
    /// 载荷。
    #[serde(default)]
    pub params: Value,
}

impl Event {
    /// 状态变更事件。
    ///
    /// `revision` 是引擎的单调递增版本号（每成功改一次状态 +1），客户端可以据此判断
    /// 「我看到的快照是不是旧的」。当前服务端广播用的是带 `command` 的形态（见上），
    /// 这个构造函数留给按 revision 订阅的实现与测试。
    pub fn state_changed(revision: u64) -> Self {
        Self {
            event: "state.changed".to_owned(),
            params: json!({ "revision": revision }),
        }
    }
}

#[cfg(test)]
mod tests {
    // 测试里允许 unwrap：断言失败即测试失败。
    #![allow(clippy::unwrap_used)]

    use super::*;

    /// 辅助函数：跑一行输入，断言一定有换行，再把响应解析回来。
    fn response_of(line: &str) -> Response {
        let mut engine = Engine::new();
        let out = handle_line(&mut engine, line);
        assert!(out.ends_with('\n'));
        serde_json::from_str(out.trim_end()).unwrap()
    }

    /// 成功路径：`seq` 必须原样回声（客户端靠它配对），`result` 是引擎返回值。
    #[test]
    fn ok_response_carries_seq_and_result() {
        let response = response_of(
            r#"{"id":"dsp.set_effect","params":{"effect":"bass","value":6.5},"seq":7}"#,
        );
        assert!(response.ok);
        assert_eq!(response.seq, 7);
        assert_eq!(response.result.unwrap()["value"], json!(6.5));
    }

    /// 引擎拒绝（0–10 之外的 99）必须变成 `ok:false` + 结构化 `code`，
    /// 而不是把错误吞掉或 panic；`message` 非空（给人看的原因）。
    #[test]
    fn command_error_becomes_structured_error() {
        let response =
            response_of(r#"{"id":"dsp.set_effect","params":{"effect":"bass","value":99}}"#);
        assert!(!response.ok);
        let error = response.error.unwrap();
        assert_eq!(error.code, "rejected");
        assert!(!error.message.is_empty());
    }

    /// 「handle_line 永不 panic」的核心回归：坏 JSON 只是 `bad_request`。
    #[test]
    fn malformed_json_is_bad_request_not_panic() {
        let response = response_of("{not json");
        assert!(!response.ok);
        assert_eq!(response.error.unwrap().code, "bad_request");
    }

    /// `Request` 自身的 serde 往返：客户端/服务端用的是同一份定义，不能一边能写、
    /// 另一边读不回来。
    #[test]
    fn request_round_trip() {
        let request = Request::new("dsp.set_power", json!({"power": false}));
        let line = serde_json::to_string(&request).unwrap();
        let parsed: Request = serde_json::from_str(&line).unwrap();
        assert_eq!(parsed, request);
    }

    /// 事件编解码往返：`state.changed` 的 payload 不能在路上丢字段。
    #[test]
    fn state_changed_event_survives_round_trip() {
        let event = Event::state_changed(42);
        let line = serde_json::to_string(&event).unwrap();
        let parsed: Event = serde_json::from_str(&line).unwrap();
        assert_eq!(parsed, event);
    }
}
