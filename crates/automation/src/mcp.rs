// SPDX-License-Identifier: AGPL-3.0-or-later
//! MCP（Model Context Protocol）适配层：把 MCP 的工具调用原样转成控制通道命令。
//!
//! 设计见 ADR-0037。三条边界：
//!
//! 1. **不碰引擎**：本模块只依赖 [`CommandChannel`]（生产里是懒连接的控制通道
//!    客户端），既不知道 DSP 也不知道音频线程；
//! 2. **不做二次校验**：工具参数就是命令参数，原样转发，校验与错误码的唯一来源
//!    仍是 `Engine::execute`；
//! 3. **不写 stdout**：`serve` 的写入端由调用方给（二进制里是进程 stdout），
//!    协议流之外一个字节都不能混进去——诊断一律走 stderr。
//!
//! 协议形状：stdio 上的行分隔 JSON-RPC 2.0。实现的三个修订
//! （`2024-11-05` / `2025-03-26` / `2025-06-18`）在这条链路上没有差异，
//! 客户端请求其中之一就原样回显。

use std::io::{BufRead, Write};
use std::path::PathBuf;

use serde_json::{Value, json};

use crate::client::{ClientError, ControlClient};

/// 支持的 MCP 协议修订（按时间顺序）。
pub const PROTOCOL_VERSIONS: [&str; 3] = ["2024-11-05", "2025-03-26", "2025-06-18"];
/// 客户端要了我们不认识的修订时回这个（最新的已知版本）。
pub const DEFAULT_PROTOCOL_VERSION: &str = "2025-06-18";
/// `serverInfo.name`。
pub const SERVER_NAME: &str = "voxficere-mcp";

// JSON-RPC 错误码（只用到这几个）。
const PARSE_ERROR: i64 = -32700;
const INVALID_REQUEST: i64 = -32600;
const METHOD_NOT_FOUND: i64 = -32601;
const INVALID_PARAMS: i64 = -32602;

/// 工具调用的后端。
///
/// 生产实现是 [`LazyClient`]；测试里换成记录调用的假实现，这样协议层可以在没有
/// socket、没有引擎的情况下被逐条断言。
pub trait CommandChannel {
    /// 执行一条命令。`Err` 是人话（会原样进 `content[0].text` 并置 `isError`）。
    fn call(&mut self, id: &str, params: Value) -> Result<Value, String>;
}

/// 懒连接的控制通道客户端。
///
/// MCP 客户端可能在 voxficere 之前就拉起 server，而且会长期持有它：所以这里不在
/// 启动时连接，第一次 `tools/call` 才连；连接类错误会把内部句柄丢掉，下次调用重试。
/// 引擎返回的业务错误（`rejected`/`invalid_params` 等）不丢连接——那是正常应答。
pub struct LazyClient {
    path: Option<PathBuf>,
    client: Option<ControlClient>,
}

impl LazyClient {
    /// 用默认控制 socket（`$XDG_RUNTIME_DIR/voxficere/control.sock`，或
    /// `VOXFICERE_CONTROL_SOCKET` 覆盖值）。
    pub fn new() -> Self {
        Self {
            path: None,
            client: None,
        }
    }

    /// 指定 socket 路径（测试与多实例联调用）。
    pub fn with_path(path: impl Into<PathBuf>) -> Self {
        Self {
            path: Some(path.into()),
            client: None,
        }
    }

    /// 已经连上过一次（仅供诊断，不参与协议）。
    pub fn is_connected(&self) -> bool {
        self.client.is_some()
    }

    fn connect(&self) -> Result<ControlClient, ClientError> {
        match &self.path {
            Some(path) => ControlClient::connect(path),
            None => ControlClient::connect_default(),
        }
    }
}

impl Default for LazyClient {
    fn default() -> Self {
        Self::new()
    }
}

impl CommandChannel for LazyClient {
    fn call(&mut self, id: &str, params: Value) -> Result<Value, String> {
        if self.client.is_none() {
            match self.connect() {
                Ok(client) => self.client = Some(client),
                Err(error) => {
                    return Err(format!("voxficere 没在跑，先启动它再试（{error}）"));
                }
            }
        }
        let Some(client) = self.client.as_mut() else {
            // 上面的分支已经保证连上了；这里只是防御，不 panic。
            return Err("控制通道未连接".to_owned());
        };
        match client.call(id, params) {
            Ok(value) => Ok(value),
            Err(error) => {
                // 通道类故障丢掉句柄，下一次调用重新连；业务错误保留连接。
                if matches!(error, ClientError::Connect { .. } | ClientError::Io(_)) {
                    self.client = None;
                }
                Err(error.to_string())
            }
        }
    }
}

/// 一个 MCP 工具：名字、对应的命令 id、描述与入参 schema。
#[derive(Debug, Clone)]
pub struct ToolDef {
    /// MCP 侧的工具名（扁平 snake_case，客户端友好）。
    pub name: &'static str,
    /// 对应的命令 id。
    pub command: &'static str,
    /// 给模型看的说明：做什么、取值范围、失败会怎样。
    pub description: &'static str,
    /// JSON Schema（`inputSchema`）。
    pub schema: Value,
}

/// 无参数工具的 schema。
fn no_args() -> Value {
    json!({ "type": "object", "properties": {}, "additionalProperties": false })
}

/// 全部工具。与 `Engine::execute` 的命令表一一对应（21 条）。
pub fn tools() -> Vec<ToolDef> {
    vec![
        ToolDef {
            name: "get_status",
            command: "app.status",
            description: "读取完整状态快照：电源、五个效果值、主增益/平衡/音量均衡、\
                          EQ 段与段数、当前输出设备、界面语言、开机自启、revision。",
            schema: no_args(),
        },
        ToolDef {
            name: "get_stream_status",
            command: "stream.status",
            description: "读取音频流统计：有没有流经过我们（0/1）、延迟估计（ms）、\
                          xrun 累计帧数、是否处于旁路。",
            schema: no_args(),
        },
        ToolDef {
            name: "set_power",
            command: "dsp.set_power",
            description: "处理总开关。false 时音频原样直通（流还在，但不做任何处理）。",
            schema: json!({
                "type": "object",
                "properties": { "power": { "type": "boolean", "description": "true 处理音频，false 直通" } },
                "required": ["power"],
                "additionalProperties": false
            }),
        },
        ToolDef {
            name: "set_effect",
            command: "dsp.set_effect",
            description: "设置五个效果之一的强度（0–10）。effect 取 fidelity/ambience/\
                          surround/dynamic_boost/bass。",
            schema: json!({
                "type": "object",
                "properties": {
                    "effect": {
                        "type": "string",
                        "enum": ["fidelity", "ambience", "surround", "dynamic_boost", "bass"],
                        "description": "效果名（与界面一致：清晰度/环境声/环绕/动态提升/低音）"
                    },
                    "value": { "type": "number", "minimum": 0.0, "maximum": 10.0, "description": "强度" }
                },
                "required": ["effect", "value"],
                "additionalProperties": false
            }),
        },
        ToolDef {
            name: "set_master_gain",
            command: "dsp.set_master_gain",
            description: "主增益（dB），范围 ±20。",
            schema: json!({
                "type": "object",
                "properties": { "db": { "type": "number", "minimum": -20.0, "maximum": 20.0 } },
                "required": ["db"],
                "additionalProperties": false
            }),
        },
        ToolDef {
            name: "set_balance",
            command: "dsp.set_balance",
            description: "左右平衡（dB），范围 ±20，0 为居中。",
            schema: json!({
                "type": "object",
                "properties": { "db": { "type": "number", "minimum": -20.0, "maximum": 20.0 } },
                "required": ["db"],
                "additionalProperties": false
            }),
        },
        ToolDef {
            name: "set_leveling",
            command: "dsp.set_leveling",
            description: "音量均衡档位（0–4，0 为关闭）。这是档位不是 dB。",
            schema: json!({
                "type": "object",
                "properties": { "db": { "type": "number", "minimum": 0.0, "maximum": 4.0 } },
                "required": ["db"],
                "additionalProperties": false
            }),
        },
        ToolDef {
            name: "set_eq",
            command: "dsp.set_eq",
            description: "图形 EQ 总开关（关掉时各段增益保留）。",
            schema: json!({
                "type": "object",
                "properties": { "on": { "type": "boolean" } },
                "required": ["on"],
                "additionalProperties": false
            }),
        },
        ToolDef {
            name: "set_eq_band",
            command: "dsp.set_eq_band",
            description: "设置某一段的中心频率与/或增益。两个可选字段至少给一个；\
                          频率 10–24000 Hz，增益 ±12 dB。",
            schema: json!({
                "type": "object",
                "properties": {
                    "index": { "type": "integer", "minimum": 0, "description": "段下标（0 基，必须小于当前段数）" },
                    "frequency_hz": { "type": "number", "minimum": 10.0, "maximum": 24000.0 },
                    "gain_db": { "type": "number", "minimum": -12.0, "maximum": 12.0 }
                },
                "required": ["index"],
                "additionalProperties": false
            }),
        },
        ToolDef {
            name: "set_num_bands",
            command: "dsp.set_num_bands",
            description: "切换 EQ 段数。会重建 EQ：新段按默认频率、0 dB 起始。",
            schema: json!({
                "type": "object",
                "properties": {
                    "count": { "type": "integer", "enum": [5, 10, 15, 20, 31] }
                },
                "required": ["count"],
                "additionalProperties": false
            }),
        },
        ToolDef {
            name: "list_devices",
            command: "device.list",
            description: "列出可选输出设备（名字、显示名、是否系统默认）与当前选择。",
            schema: no_args(),
        },
        ToolDef {
            name: "select_device",
            command: "device.select",
            description: "选择输出设备；name 传 null 表示跟随系统默认。",
            schema: json!({
                "type": "object",
                "properties": {
                    "name": { "type": ["string", "null"], "description": "设备 node.name；null = 跟随系统默认" }
                },
                "required": ["name"],
                "additionalProperties": false
            }),
        },
        ToolDef {
            name: "list_presets",
            command: "preset.list",
            description: "列出用户预设（.vxf 文件名）与内置预设（Bonus 与 Default）。",
            schema: no_args(),
        },
        ToolDef {
            name: "load_preset",
            command: "preset.load",
            description: "载入预设：先找用户预设，再回落内置预设（大小写不敏感）。",
            schema: json!({
                "type": "object",
                "properties": { "name": { "type": "string", "description": "预设名，不含 .vxf 后缀" } },
                "required": ["name"],
                "additionalProperties": false
            }),
        },
        ToolDef {
            name: "save_preset",
            command: "preset.save",
            description: "把当前设置保存成用户预设（写入 $XDG_DATA_HOME/voxficere/presets）。",
            schema: json!({
                "type": "object",
                "properties": { "name": { "type": "string", "description": "文件名（不含 .vxf），不能带路径分隔符" } },
                "required": ["name"],
                "additionalProperties": false
            }),
        },
        ToolDef {
            name: "import_fac",
            command: "preset.import_fac",
            description: "导入上游 FxSound 的 .fac 预设文件（段数不匹配时只搬前 N 段）。",
            schema: json!({
                "type": "object",
                "properties": { "path": { "type": "string", "description": "文件系统路径" } },
                "required": ["path"],
                "additionalProperties": false
            }),
        },
        ToolDef {
            name: "export_fac",
            command: "preset.export_fac",
            description: "把当前设置导出成 .fac（与上游互通）。",
            schema: json!({
                "type": "object",
                "properties": { "path": { "type": "string", "description": "目标文件路径" } },
                "required": ["path"],
                "additionalProperties": false
            }),
        },
        ToolDef {
            name: "set_language",
            command: "ui.set_language",
            description: "界面语言（null = 跟随系统区域设置）。只影响界面，不影响声音。",
            schema: json!({
                "type": "object",
                "properties": {
                    "language": { "type": ["string", "null"], "enum": ["zh_CN", "en_US", null] }
                },
                "required": ["language"],
                "additionalProperties": false
            }),
        },
        ToolDef {
            name: "set_autostart",
            command: "app.autostart",
            description: "开机自启（写/删 ~/.config/autostart/voxficere.desktop）。",
            schema: json!({
                "type": "object",
                "properties": { "enabled": { "type": "boolean" } },
                "required": ["enabled"],
                "additionalProperties": false
            }),
        },
        ToolDef {
            name: "get_spectrum",
            command: "spectrum.get",
            description: "读取十段频谱电平（0..1）与 available。没有音频图时全零。",
            schema: no_args(),
        },
        ToolDef {
            name: "quit",
            command: "app.quit",
            description: "让 voxficere 退出（会还原系统默认输出）。慎用：这等价于关掉用户的音频处理。",
            schema: no_args(),
        },
    ]
}

/// MCP 服务端：一个 `CommandChannel` + 一小段协议状态。
pub struct Server<C: CommandChannel> {
    channel: C,
}

impl<C: CommandChannel> Server<C> {
    /// 用给定的后端建一个服务端。协议本身无状态，`initialize` 与否都不影响后续调用
    /// （MCP 客户端有时会跳过握手直接 `tools/list`，这里选择宽容处理）。
    pub fn new(channel: C) -> Self {
        Self { channel }
    }

    /// 处理一行 JSON-RPC，返回要写回的一行（`None` = 通知，不回）。
    pub fn handle_line(&mut self, line: &str) -> Option<String> {
        let request: Value = match serde_json::from_str(line) {
            Ok(value) => value,
            Err(error) => {
                // 解析失败连 id 都读不到，按规范用 null id 回错误。
                return Some(render(error_response(
                    Value::Null,
                    PARSE_ERROR,
                    &format!("JSON 解析失败：{error}"),
                )));
            }
        };
        self.handle_request(request).map(render)
    }

    fn handle_request(&mut self, request: Value) -> Option<Value> {
        let id = request.get("id").cloned();
        // 没有 id = 通知：处理但绝不回包（否则客户端会把它当成对不上号的响应）。
        let notification = id.is_none();
        let Some(method) = request.get("method").and_then(Value::as_str) else {
            return if notification {
                None
            } else {
                Some(error_response(
                    id.unwrap_or(Value::Null),
                    INVALID_REQUEST,
                    "缺少 method",
                ))
            };
        };
        let params = request.get("params").cloned().unwrap_or(Value::Null);

        match method {
            "initialize" => {
                if notification {
                    return None;
                }
                let requested = params
                    .get("protocolVersion")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let version = if PROTOCOL_VERSIONS.contains(&requested) {
                    requested
                } else {
                    DEFAULT_PROTOCOL_VERSION
                };
                Some(ok(
                    id.unwrap_or(Value::Null),
                    json!({
                        "protocolVersion": version,
                        "capabilities": { "tools": { "listChanged": false } },
                        "serverInfo": {
                            "name": SERVER_NAME,
                            "version": env!("CARGO_PKG_VERSION"),
                        }
                    }),
                ))
            }
            // 握手完成 / 取消请求：都不需要回包。
            "notifications/initialized" | "notifications/cancelled" => None,
            "ping" => {
                if notification {
                    None
                } else {
                    Some(ok(id.unwrap_or(Value::Null), json!({})))
                }
            }
            "tools/list" => {
                if notification {
                    return None;
                }
                let tools: Vec<Value> = tools()
                    .into_iter()
                    .map(|tool| {
                        json!({
                            "name": tool.name,
                            "description": tool.description,
                            "inputSchema": tool.schema,
                        })
                    })
                    .collect();
                Some(ok(id.unwrap_or(Value::Null), json!({ "tools": tools })))
            }
            "tools/call" => {
                if notification {
                    return None;
                }
                Some(self.call_tool(id.unwrap_or(Value::Null), params))
            }
            other => {
                if notification {
                    None
                } else {
                    Some(error_response(
                        id.unwrap_or(Value::Null),
                        METHOD_NOT_FOUND,
                        &format!("不支持的方法：{other}"),
                    ))
                }
            }
        }
    }

    /// `tools/call`：找工具 → 参数原样转发 → 把结果包成 MCP 的 content 形状。
    ///
    /// 工具执行失败（引擎拒绝、连不上实例）按 MCP 约定回 `isError: true` 的**成功**
    /// 响应，而不是 JSON-RPC error——客户端（模型）需要读到错误文本才能纠正参数。
    fn call_tool(&mut self, id: Value, params: Value) -> Value {
        let Some(name) = params.get("name").and_then(Value::as_str) else {
            return error_response(id, INVALID_PARAMS, "tools/call 缺少 name");
        };
        let Some(tool) = tools().into_iter().find(|tool| tool.name == name) else {
            return error_response(id, INVALID_PARAMS, &format!("没有这个工具：{name}"));
        };
        let arguments = params.get("arguments").cloned().unwrap_or(Value::Null);
        let arguments = if arguments.is_null() {
            json!({})
        } else {
            arguments
        };
        match self.channel.call(tool.command, arguments) {
            Ok(value) => ok(
                id,
                json!({
                    "content": [{ "type": "text", "text": pretty(&value) }],
                    "isError": false,
                }),
            ),
            Err(message) => ok(
                id,
                json!({
                    "content": [{ "type": "text", "text": message }],
                    "isError": true,
                }),
            ),
        }
    }
}

/// 跑 stdio 循环：逐行读请求、逐行写响应、遇 EOF 结束。
///
/// 只做「读一行 → 处理 → 写一行」，不缓冲响应、不并发——MCP 客户端按顺序发请求，
/// 顺序回包最简单也最不容易错。空行跳过（有些客户端收尾会多写一个换行）。
pub fn serve<C: CommandChannel, R: BufRead, W: Write>(
    channel: C,
    input: R,
    mut output: W,
) -> std::io::Result<()> {
    let mut server = Server::new(channel);
    for line in input.lines() {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        if let Some(response) = server.handle_line(&line) {
            writeln!(output, "{response}")?;
            output.flush()?;
        }
    }
    Ok(())
}

fn ok(id: Value, result: Value) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "result": result })
}

fn error_response(id: Value, code: i64, message: &str) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": message } })
}

fn render(value: Value) -> String {
    value.to_string()
}

/// 结果按 pretty JSON 写进 content，模型读起来比一行压缩串省力。
fn pretty(value: &Value) -> String {
    serde_json::to_string_pretty(value).unwrap_or_else(|_| value.to_string())
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use super::*;

    /// 记录调用、按预设返回值应答的假通道：协议层测试不需要 socket。
    #[derive(Default)]
    struct Fake {
        calls: Vec<(String, Value)>,
        fail: Option<String>,
    }

    impl CommandChannel for Fake {
        fn call(&mut self, id: &str, params: Value) -> Result<Value, String> {
            self.calls.push((id.to_owned(), params));
            match &self.fail {
                Some(message) => Err(message.clone()),
                None => Ok(json!({ "ok": true, "id": id })),
            }
        }
    }

    fn call(server: &mut Server<Fake>, line: &str) -> Value {
        let response = server.handle_line(line).expect("请求应当有响应");
        serde_json::from_str(&response).expect("响应必须是合法 JSON")
    }

    #[test]
    fn initialize_echoes_supported_version() {
        let mut server = Server::new(Fake::default());
        let response = call(
            &mut server,
            r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"t","version":"1"}}}"#,
        );
        assert_eq!(response["result"]["protocolVersion"], json!("2025-06-18"));
        assert_eq!(response["result"]["serverInfo"]["name"], json!(SERVER_NAME));
        assert_eq!(response["id"], json!(1));
    }

    #[test]
    fn unknown_protocol_version_falls_back_to_latest_known() {
        let mut server = Server::new(Fake::default());
        let response = call(
            &mut server,
            r#"{"jsonrpc":"2.0","id":2,"method":"initialize","params":{"protocolVersion":"1999-01-01"}}"#,
        );
        assert_eq!(
            response["result"]["protocolVersion"],
            json!(DEFAULT_PROTOCOL_VERSION)
        );
    }

    #[test]
    fn initialization_notification_gets_no_response() {
        let mut server = Server::new(Fake::default());
        assert!(
            server
                .handle_line(r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#)
                .is_none()
        );
    }

    #[test]
    fn tools_list_covers_every_command_once() {
        let mut server = Server::new(Fake::default());
        let response = call(
            &mut server,
            r#"{"jsonrpc":"2.0","id":3,"method":"tools/list"}"#,
        );
        let tools = response["result"]["tools"].as_array().expect("tools 数组");
        assert_eq!(tools.len(), 21, "命令表 21 条，工具也要 21 个");
        let mut commands: Vec<&str> = super::tools().iter().map(|tool| tool.command).collect();
        commands.sort_unstable();
        commands.dedup();
        assert_eq!(commands.len(), 21, "一个命令只能有一个工具，避免名字打架");
        // 每个工具都必须有非空描述与 object schema，客户端才画得出表单。
        for tool in tools {
            assert!(
                tool["description"]
                    .as_str()
                    .is_some_and(|text| !text.is_empty())
            );
            assert_eq!(tool["inputSchema"]["type"], json!("object"));
        }
    }

    #[test]
    fn tools_call_forwards_arguments_verbatim() {
        let mut server = Server::new(Fake {
            calls: Vec::new(),
            fail: None,
        });
        let response = call(
            &mut server,
            r#"{"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"set_effect","arguments":{"effect":"bass","value":6}}}"#,
        );
        assert_eq!(response["result"]["isError"], json!(false));
        // 参数一个字段都不能改：MCP 层不做二次校验，引擎才是唯一裁判。
        assert_eq!(
            server.channel.calls,
            vec![(
                "dsp.set_effect".to_owned(),
                json!({"effect":"bass","value":6})
            )]
        );
    }

    #[test]
    fn tools_call_without_arguments_sends_empty_object() {
        let mut server = Server::new(Fake::default());
        let response = call(
            &mut server,
            r#"{"jsonrpc":"2.0","id":5,"method":"tools/call","params":{"name":"get_status"}}"#,
        );
        assert_eq!(response["result"]["isError"], json!(false));
        assert_eq!(
            server.channel.calls,
            vec![("app.status".to_owned(), json!({}))]
        );
    }

    #[test]
    fn engine_rejection_becomes_is_error_content() {
        let mut server = Server::new(Fake {
            calls: Vec::new(),
            fail: Some("rejected: 效果强度超出 0–10".to_owned()),
        });
        let response = call(
            &mut server,
            r#"{"jsonrpc":"2.0","id":6,"method":"tools/call","params":{"name":"set_power","arguments":{"power":true}}}"#,
        );
        // MCP 约定：工具执行失败是「成功的响应 + isError」，不是 JSON-RPC error。
        assert_eq!(response["result"]["isError"], json!(true));
        assert_eq!(
            response["result"]["content"][0]["text"],
            json!("rejected: 效果强度超出 0–10")
        );
        assert!(response.get("error").is_none());
    }

    #[test]
    fn unknown_tool_and_unknown_method_are_protocol_errors() {
        let mut server = Server::new(Fake::default());
        let bad_tool = call(
            &mut server,
            r#"{"jsonrpc":"2.0","id":7,"method":"tools/call","params":{"name":"nope"}}"#,
        );
        assert_eq!(bad_tool["error"]["code"], json!(INVALID_PARAMS));

        let bad_method = call(
            &mut server,
            r#"{"jsonrpc":"2.0","id":8,"method":"resources/list"}"#,
        );
        assert_eq!(bad_method["error"]["code"], json!(METHOD_NOT_FOUND));
    }

    #[test]
    fn malformed_json_is_a_parse_error() {
        let mut server = Server::new(Fake::default());
        let response = call(&mut server, "not json");
        assert_eq!(response["error"]["code"], json!(PARSE_ERROR));
        assert_eq!(response["id"], Value::Null);
    }

    #[test]
    fn serve_loops_over_lines_and_skips_blank_ones() {
        let input = concat!(
            r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}"#,
            "\n\n",
            r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"get_status"}}"#,
            "\n"
        );
        let mut output = Vec::new();
        serve(Fake::default(), input.as_bytes(), &mut output).unwrap();
        let text = String::from_utf8(output).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 2, "空行不该产生响应：{text}");
        assert!(lines[0].contains(r#""protocolVersion""#));
        assert!(lines[1].contains(r#""isError":false"#));
    }

    /// 端到端：真的起一个控制服务端，让 `LazyClient` 连上去跑完握手与一次调用。
    ///
    /// 这条测试守住的是「懒连接」——MCP server 先起、引擎后起也能工作；以及
    /// 命令 id 与工具表的映射没有写错（写错在这里会表现为引擎回 unknown_command）。
    #[test]
    fn lazy_client_talks_to_a_real_control_server() {
        use std::sync::atomic::Ordering;

        use crate::server::ControlServer;

        let base = std::env::temp_dir().join(format!("voxficere-mcp-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let path = base.join("control.sock");
        let server = ControlServer::bind(&path, voxficere_engine::Engine::new())
            .expect("绑定 socket 应当成功");
        let stop = server.stop_flag();
        let handle = std::thread::spawn(move || server.run().expect("服务端应当正常退出"));

        let mut mcp = Server::new(LazyClient::with_path(&path));
        let init = mcp.handle_line(r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}"#);
        assert!(init.unwrap().contains("voxficere-mcp"));

        let status = mcp
            .handle_line(
                r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"get_status"}}"#,
            )
            .expect("应当有响应");
        let value: Value = serde_json::from_str(&status).unwrap();
        assert_eq!(
            value["result"]["isError"],
            json!(false),
            "引擎拒绝：{status}"
        );
        assert!(
            value["result"]["content"][0]["text"]
                .as_str()
                .is_some_and(|text| text.contains("revision")),
            "状态快照里应当有 revision：{status}"
        );

        stop.store(true, Ordering::Relaxed);
        handle.join().expect("服务端线程应当结束");
        let _ = std::fs::remove_dir_all(&base);
    }

    /// 没有实例在跑时，工具调用必须给出可读错误而不是 panic 或空响应。
    #[test]
    fn missing_instance_is_reported_as_tool_error() {
        let path = std::env::temp_dir().join(format!(
            "voxficere-mcp-missing-{}/control.sock",
            std::process::id()
        ));
        let mut server = Server::new(LazyClient::with_path(&path));
        let response = server
            .handle_line(
                r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"get_status"}}"#,
            )
            .expect("应当有响应");
        let value: Value = serde_json::from_str(&response).unwrap();
        assert_eq!(value["result"]["isError"], json!(true));
        assert!(
            value["result"]["content"][0]["text"]
                .as_str()
                .is_some_and(|text| text.contains("没在跑")),
            "错误文案要告诉用户先启动 voxficere：{response}"
        );
    }
}
