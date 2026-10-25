// SPDX-License-Identifier: AGPL-3.0-or-later
//! `voxficere-cli`：与 GUI 走同一套命令的终端入口。
//!
//! M0 是进程内调用 `voxficere_automation::handle_line`；M3 起改为连
//! `$XDG_RUNTIME_DIR/voxficere/control.sock`，命令 id 与参数完全不变。

use std::process::ExitCode;

use clap::{Arg, Command};
use serde_json::{Value, json};

use voxficere_automation::{Request, Response, handle_line};
use voxficere_engine::Engine;

fn cli() -> Command {
    Command::new("voxficere-cli")
        .version(env!("CARGO_PKG_VERSION"))
        .about("voxficere 命令通道客户端")
        .subcommand_required(true)
        .arg_required_else_help(true)
        .subcommand(Command::new("status").about("打印引擎状态"))
        .subcommand(
            Command::new("command")
                .about("原样执行一条 JSON 请求")
                .arg(Arg::new("json").required(true).value_name("JSON")),
        )
        .subcommand(
            Command::new("power").about("开关 DSP 处理").arg(
                Arg::new("state")
                    .required(true)
                    .value_parser(["on", "off"])
                    .value_name("on|off"),
            ),
        )
        .subcommand(
            Command::new("effect")
                .about("设置某个效果的量（0–10）")
                .arg(
                    Arg::new("effect")
                        .required(true)
                        .value_name("NAME")
                        .help("fidelity/ambience/surround/dynamic_boost/bass"),
                )
                .arg(
                    Arg::new("value")
                        .required(true)
                        .value_parser(clap::value_parser!(f64))
                        .value_name("VALUE"),
                ),
        )
        .subcommand(
            Command::new("eq")
                .about("设置 EQ 某段增益（dB，±12）")
                .arg(
                    Arg::new("band")
                        .required(true)
                        .value_parser(clap::value_parser!(usize))
                        .value_name("BAND"),
                )
                .arg(
                    Arg::new("db")
                        .required(true)
                        .value_parser(clap::value_parser!(f64))
                        .value_name("DB"),
                ),
        )
        .subcommand(
            Command::new("bands")
                .about("设置 EQ 段数（5/10/15/20/31）")
                .arg(
                    Arg::new("count")
                        .required(true)
                        .value_parser(clap::value_parser!(usize))
                        .value_name("COUNT"),
                ),
        )
        .subcommand(
            Command::new("gain").about("设置主增益（dB，±20）").arg(
                Arg::new("db")
                    .required(true)
                    .value_parser(clap::value_parser!(f64))
                    .value_name("DB"),
            ),
        )
        .subcommand(
            Command::new("balance")
                .about("设置声道平衡（dB，±20）")
                .arg(
                    Arg::new("db")
                        .required(true)
                        .value_parser(clap::value_parser!(f64))
                        .value_name("DB"),
                ),
        )
        .subcommand(
            Command::new("leveling")
                .about("设置音量均衡（dB，0–4）")
                .arg(
                    Arg::new("db")
                        .required(true)
                        .value_parser(clap::value_parser!(f64))
                        .value_name("DB"),
                ),
        )
}

fn number(matches: &clap::ArgMatches, id: &str) -> f64 {
    matches.get_one::<f64>(id).copied().unwrap_or(f64::NAN)
}

fn count(matches: &clap::ArgMatches, id: &str) -> usize {
    matches.get_one::<usize>(id).copied().unwrap_or(usize::MAX)
}

fn text(matches: &clap::ArgMatches, id: &str) -> String {
    matches.get_one::<String>(id).cloned().unwrap_or_default()
}

fn request_from(matches: &clap::ArgMatches) -> Request {
    let Some((name, sub)) = matches.subcommand() else {
        // `subcommand_required(true)` 保证不会走到这里；保守返回一个必然报错的请求。
        return Request::new("__invalid__", Value::Null);
    };
    match name {
        "status" => Request::new("stream.status", json!({})),
        "command" => serde_json::from_str(&text(sub, "json")).unwrap_or(Request {
            id: "__invalid__".to_owned(),
            params: Value::Null,
            seq: 0,
        }),
        "power" => Request::new(
            "dsp.set_power",
            json!({ "power": text(sub, "state") == "on" }),
        ),
        "effect" => Request::new(
            "dsp.set_effect",
            json!({ "effect": text(sub, "effect"), "value": number(sub, "value") }),
        ),
        "eq" => Request::new(
            "dsp.set_eq_band",
            json!({ "band": count(sub, "band"), "db": number(sub, "db") }),
        ),
        "bands" => Request::new("dsp.set_num_bands", json!({ "count": count(sub, "count") })),
        "gain" => Request::new("dsp.set_master_gain", json!({ "db": number(sub, "db") })),
        "balance" => Request::new("dsp.set_balance", json!({ "db": number(sub, "db") })),
        "leveling" => Request::new("dsp.set_leveling", json!({ "db": number(sub, "db") })),
        _ => Request::new("__invalid__", Value::Null),
    }
}

fn main() -> ExitCode {
    let matches = cli().get_matches();
    let request = request_from(&matches);

    let line = match serde_json::to_string(&request) {
        Ok(line) => line,
        Err(error) => {
            eprintln!("voxficere-cli: 无法编码请求：{error}");
            return ExitCode::FAILURE;
        }
    };

    let mut engine = Engine::new();
    let output = handle_line(&mut engine, &line);
    let response: Response = match serde_json::from_str(output.trim_end()) {
        Ok(response) => response,
        Err(error) => {
            eprintln!("voxficere-cli: 无法解析引擎响应：{error}");
            return ExitCode::FAILURE;
        }
    };

    if response.ok {
        match response.result {
            Some(result) => match serde_json::to_string_pretty(&result) {
                Ok(pretty) => println!("{pretty}"),
                Err(error) => {
                    eprintln!("voxficere-cli: 无法输出结果：{error}");
                    return ExitCode::FAILURE;
                }
            },
            None => println!("ok"),
        }
        ExitCode::SUCCESS
    } else {
        match response.error {
            Some(error) => eprintln!("{}: {}", error.code, error.message),
            None => eprintln!("unknown_error"),
        }
        ExitCode::FAILURE
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    fn request(args: &[&str]) -> Request {
        let matches = cli().get_matches_from(args);
        request_from(&matches)
    }

    #[test]
    fn power_on_maps_to_true() {
        let request = request(&["voxficere-cli", "power", "on"]);
        assert_eq!(request.id, "dsp.set_power");
        assert_eq!(request.params["power"], json!(true));
    }

    #[test]
    fn status_uses_stream_status() {
        assert_eq!(request(&["voxficere-cli", "status"]).id, "stream.status");
    }

    #[test]
    fn effect_carries_name_and_value() {
        let request = request(&["voxficere-cli", "effect", "bass", "6.5"]);
        assert_eq!(request.params["effect"], json!("bass"));
        assert_eq!(request.params["value"], json!(6.5));
    }

    #[test]
    fn broken_json_command_becomes_invalid_id() {
        let request = request(&["voxficere-cli", "command", "{oops"]);
        assert_eq!(request.id, "__invalid__");
    }
}
