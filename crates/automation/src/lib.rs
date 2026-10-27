// SPDX-License-Identifier: AGPL-3.0-or-later
//! 控制通道的协议层（JSONL 双工）。
//!
//! M0 实现协议编解码与「一行请求 → 一行响应」的纯函数；socket 监听在 M3 接上
//! （`$XDG_RUNTIME_DIR/voxficere/control.sock`，权限 0600）。
//!
//! 协议形状（见 `docs/architecture.md`）：
//!
//! ```jsonc
//! {"id":"dsp.set_effect","params":{"effect":"bass","value":6.5},"seq":1}
//! {"seq":1,"ok":true,"result":{"effect":"bass","value":6.5,"revision":1}}
//! {"seq":1,"ok":false,"error":{"code":"rejected","message":"..."}}
//! ```

pub mod client;
pub mod server;
pub use client::{ClientError, ControlClient};
pub use server::ControlServer;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use voxficere_engine::{CommandError, Engine};

/// 一行请求。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Request {
    /// 命令 id，例如 `dsp.set_effect`。
    pub id: String,
    /// 参数（缺省为 `null`）。
    #[serde(default)]
    pub params: Value,
    /// 客户端自己的序号，响应原样带回。
    #[serde(default)]
    pub seq: u64,
}

impl Request {
    /// 构造一条命令请求。
    pub fn new(id: impl Into<String>, params: Value) -> Self {
        Self {
            id: id.into(),
            params,
            seq: 0,
        }
    }
}

/// 一行响应。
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
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ErrorBody {
    /// 稳定错误码。
    pub code: String,
    /// 人类可读说明。
    pub message: String,
}

/// 处理一行输入，返回一行响应（含换行）。
///
/// 任何输入都不会 panic：解析失败就是一条 `bad_request` 响应。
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

fn error_body(error: &CommandError) -> ErrorBody {
    ErrorBody {
        code: error.code().to_owned(),
        message: error.to_string(),
    }
}

/// 事件推送（单向）。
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
    pub fn state_changed(revision: u64) -> Self {
        Self {
            event: "state.changed".to_owned(),
            params: json!({ "revision": revision }),
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    fn response_of(line: &str) -> Response {
        let mut engine = Engine::new();
        let out = handle_line(&mut engine, line);
        assert!(out.ends_with('\n'));
        serde_json::from_str(out.trim_end()).unwrap()
    }

    #[test]
    fn ok_response_carries_seq_and_result() {
        let response = response_of(
            r#"{"id":"dsp.set_effect","params":{"effect":"bass","value":6.5},"seq":7}"#,
        );
        assert!(response.ok);
        assert_eq!(response.seq, 7);
        assert_eq!(response.result.unwrap()["value"], json!(6.5));
    }

    #[test]
    fn command_error_becomes_structured_error() {
        let response =
            response_of(r#"{"id":"dsp.set_effect","params":{"effect":"bass","value":99}}"#);
        assert!(!response.ok);
        let error = response.error.unwrap();
        assert_eq!(error.code, "rejected");
        assert!(!error.message.is_empty());
    }

    #[test]
    fn malformed_json_is_bad_request_not_panic() {
        let response = response_of("{not json");
        assert!(!response.ok);
        assert_eq!(response.error.unwrap().code, "bad_request");
    }

    #[test]
    fn request_round_trip() {
        let request = Request::new("dsp.set_power", json!({"power": false}));
        let line = serde_json::to_string(&request).unwrap();
        let parsed: Request = serde_json::from_str(&line).unwrap();
        assert_eq!(parsed, request);
    }

    #[test]
    fn state_changed_event_survives_round_trip() {
        let event = Event::state_changed(42);
        let line = serde_json::to_string(&event).unwrap();
        let parsed: Event = serde_json::from_str(&line).unwrap();
        assert_eq!(parsed, event);
    }
}
