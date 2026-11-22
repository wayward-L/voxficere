// SPDX-License-Identifier: AGPL-3.0-or-later
//! 仓库门禁与工程脚本。
//!
//! 与 soundcraft / photocraft 的做法一致：工具链的规则不靠人记，靠 `cargo xtask`。
//!
//! # 子命令全貌
//!
//! | 子命令 | 守住的契约 | 失败意味着 |
//! | --- | --- | --- |
//! | `layers` | 依赖方向 `model → format/dsp/audio-io → engine → automation → ui-egui → apps` | 有人在低层 crate 里反向 `use` 了高层 |
//! | `licenses` | 所有依赖的许可证与 AGPL-3.0-or-later 兼容 | 引入了不兼容协议的依赖 |
//! | `assets` | `assets/` 里每个文件都在 `ATTRIBUTION.md` 登记 | 拷进来的图/字体/文案来源不明 |
//! | `version` | 版本与许可证的单一出口 | （纯打印，不会失败） |
//! | `parity` | `tests/golden/parity.json` 指纹与 C++ 参考一致 | 参考实现或 golden 生成路径漂移 |
//! | `stage-*` | 各 DSP 模块与 `dfx-ref --stage *` 逐样本一致 | 移植写错了（先定性，别放宽阈值） |
//! | `e2e` | 私有 PipeWire 实例里的真实音频链路 | 路由 / 环形缓冲 / 播放流断了 |
//! | `package` | `.deb` 布局与元数据 | 交付物不完整或依赖声明漂移 |
//! | `ci` | 以上全部，按固定顺序 | 见 `ci()` 里每一步的说明 |
//!
//! # 设计约束
//!
//! - 所有 `cargo` 子进程都带 `CARGO_NET_OFFLINE=true`：门禁不允许偷偷联网拉依赖。
//! - 缺工具链（cmake/g++/pipewire/...）时**显式失败**，不静默跳过（ADR-0013）；
//!   唯一的例外是显式设置 `VOXFICERE_SKIP_PARITY`，见 `ci()`。
//! - 本 crate 是叶子节点（`LAYERS` 里的 L8），只向下依赖 `voxficere-dsp`。

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};

use anyhow::{Context, ensure};
use clap::Command as ClapCommand;
use serde_json::Value;

mod e2e;
mod package;
mod parity;
mod stage_aural;
mod stage_dly8;
mod stage_eq;
mod stage_lex;
mod stage_mapping;
mod stage_maximizer;
mod stage_play;
mod stage_spectrum;
mod stage_wide;

/// 子命令名。
///
/// 这张表是 `cli()`（clap 定义）、`subcommand_of()`（字符串 → 枚举）、`main()`（分发）
/// 三处的唯一真相：新增子命令时三处必须同时改，漏掉 `subcommand_of` 会在运行时
/// 报「未知子命令」而不是编译期报错。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Xtask {
    /// 校验 crate 分层只向下依赖。
    Layers,
    /// 跑全部门禁：fmt → clippy → test → parity/stage-* → e2e → layers → licenses →
    /// assets → package（顺序不可换，见 `ci()`）。
    Ci,
    /// 校验依赖许可证与 AGPL-3.0-or-later 兼容。
    Licenses,
    /// 校验第三方资产都在 ATTRIBUTION.md 登记。
    Assets,
    /// 打印版本信息。
    Version,
    /// golden 指纹对拍（依赖 reference/dfx-ref，M2 起可用）。
    Parity,
    /// 私有 PipeWire 实例里的端到端测试。
    E2e,
    /// 打 Debian 包（release 构建 + dpkg-deb）。
    Package,
    /// Aural 模块级对拍：Rust `Aural` 对 `dfx-ref --stage aural`。
    StageAural,
    /// Wide 模块级对拍：Rust `Wide` 对 `dfx-ref --stage wide`。
    StageWide,
    /// Lex 模块级对拍：Rust `Lex` 对 `dfx-ref --stage lex`。
    StageLex,
    /// Dly8 模块级对拍：Rust `Dly8` 对 `dfx-ref --stage dly8`。
    StageDly8,
    /// 链级对拍：Rust `Play` 对 `dfx-ref --stage play`（唯一注册的 DSP 函数 `ply0`）。
    StagePlay,
    /// 映射表对拍：Rust 量化表对 `dfx-ref --dump-qnt` / `--dump-bass`。
    StageMapping,
    /// 频谱对拍：Rust `Spectrum` 对 `dfx-ref --stage spectrum`。
    StageSpectrum,
    /// EQ 模块级对拍：Rust `GraphicEq` 对 `dfx-ref --stage eq`。
    StageEq,
    /// Maximizer 模块级对拍：Rust `Maximizer` 对 `dfx-ref --stage maximizer`。
    StageMaximizer,
}

/// 构建 clap 命令行：一个子命令对应一个 `Xtask`。
///
/// `subcommand_required(true)` + `arg_required_else_help(true)`：直接跑 `cargo xtask`
/// 会打印帮助而不是静默成功——门禁工具最怕「什么都没跑却返回 0」。
/// 每个子命令的 `.about()` 会出现在 `cargo xtask --help` 里，所以它同时是给人看的文档。
fn cli() -> ClapCommand {
    ClapCommand::new("xtask")
        .version(env!("CARGO_PKG_VERSION"))
        .about("voxficere 工程脚本")
        .subcommand_required(true)
        .arg_required_else_help(true)
        .subcommand(ClapCommand::new("layers").about("校验 crate 分层只向下依赖"))
        .subcommand(ClapCommand::new("ci").about("跑全部本地门禁"))
        .subcommand(ClapCommand::new("licenses").about("校验依赖许可证"))
        .subcommand(ClapCommand::new("assets").about("校验资产登记"))
        .subcommand(ClapCommand::new("version").about("打印版本信息"))
        .subcommand(
            ClapCommand::new("parity")
                .about("golden 对拍（参考实现 + Rust 侧指纹）")
                .arg(
                    clap::Arg::new("update")
                        .long("update")
                        .action(clap::ArgAction::SetTrue)
                        .help("重写 tests/golden/parity.json 基线"),
                ),
        )
        .subcommand(ClapCommand::new("e2e").about("私有 PipeWire 实例里的端到端音频测试"))
        .subcommand(
            ClapCommand::new("package")
                .about("打 Debian 包（release 构建 + dpkg-deb）")
                .arg(
                    clap::Arg::new("version")
                        .long("version")
                        .value_name("VERSION")
                        .help("包版本，默认取 workspace 版本"),
                ),
        )
        .subcommand(
            ClapCommand::new("stage-aural").about("Aural 模块级对拍：Rust Aural 对 dfx-ref"),
        )
        .subcommand(ClapCommand::new("stage-wide").about("Wide 模块级对拍：Rust Wide 对 dfx-ref"))
        .subcommand(ClapCommand::new("stage-lex").about("Lex 模块级对拍：Rust Lex 对 dfx-ref"))
        .subcommand(ClapCommand::new("stage-dly8").about("Dly8 模块级对拍：Rust Dly8 对 dfx-ref"))
        .subcommand(ClapCommand::new("stage-play").about("链级对拍：Rust Play 对 dfx-ref"))
        .subcommand(
            ClapCommand::new("stage-mapping")
                .about("效果值映射表对拍：Rust 量化表对 dfx-ref --dump-qnt"),
        )
        .subcommand(ClapCommand::new("stage-spectrum").about("频谱对拍：Rust Spectrum 对 dfx-ref"))
        .subcommand(ClapCommand::new("stage-eq").about("EQ 模块级对拍：Rust GraphicEq 对 dfx-ref"))
        .subcommand(
            ClapCommand::new("stage-maximizer")
                .about("Maximizer 模块级对拍：Rust Maximizer 对 dfx-ref"),
        )
}

/// 子命令名字符串 → 枚举。clap 已经保证名字合法，这里的 `None` 只用于防御
/// 「`cli()` 里加了子命令但忘了加这一行」的情况：会打印「未知子命令」而不是 panic。
fn subcommand_of(name: &str) -> Option<Xtask> {
    match name {
        "layers" => Some(Xtask::Layers),
        "ci" => Some(Xtask::Ci),
        "licenses" => Some(Xtask::Licenses),
        "assets" => Some(Xtask::Assets),
        "version" => Some(Xtask::Version),
        "parity" => Some(Xtask::Parity),
        "e2e" => Some(Xtask::E2e),
        "package" => Some(Xtask::Package),
        "stage-aural" => Some(Xtask::StageAural),
        "stage-wide" => Some(Xtask::StageWide),
        "stage-lex" => Some(Xtask::StageLex),
        "stage-dly8" => Some(Xtask::StageDly8),
        "stage-play" => Some(Xtask::StagePlay),
        "stage-mapping" => Some(Xtask::StageMapping),
        "stage-spectrum" => Some(Xtask::StageSpectrum),
        "stage-eq" => Some(Xtask::StageEq),
        "stage-maximizer" => Some(Xtask::StageMaximizer),
        _ => None,
    }
}

/// 分层表：数字越大越靠上，只允许依赖更小的数字。
///
/// | 层 | crate | 说明 |
/// | --- | --- | --- |
/// | L0 | `voxficere-model` | 纯数据模型，不碰 IO |
/// | L1 | `voxficere-format` / `voxficere-dsp` | 容器解析与 DSP，两者并列、互不依赖 |
/// | L2 | `voxficere-audio-io` | PipeWire / 环形缓冲 |
/// | L4 | `voxficere-engine` | 控制通道与工程状态 |
/// | L5 | `voxficere-automation` | 命令 / 自动化 |
/// | L6 | `voxficere-ui-egui` / `voxficere-desktop` | 两个前端并列 |
/// | L7 | `voxficere` / `voxficere-cli` | 两个二进制入口 |
/// | L8 | `xtask` | 门禁脚本，叶子节点 |
///
/// 数字留空（L3 未使用）不影响检查，因为只比较大小。注意 `layers()` 用的是
/// `dep_layer < own_layer` 严格小于：同一层的两个 crate（format 与 dsp）互相
/// 依赖同样会被抓出来，这是刻意的——它们必须保持并列。
const LAYERS: &[(&str, u8)] = &[
    ("voxficere-model", 0),
    ("voxficere-format", 1),
    ("voxficere-dsp", 1),
    ("voxficere-audio-io", 2),
    ("voxficere-engine", 4),
    ("voxficere-automation", 5),
    ("voxficere-ui-egui", 6),
    ("voxficere-desktop", 6),
    ("voxficere", 7),
    ("voxficere-cli", 7),
    ("voxficere-mcp", 7),
    ("xtask", 8),
];

/// 允许与 AGPL-3.0-or-later 共存的许可证标识。
const ALLOWED_LICENSES: &[&str] = &[
    "AGPL-3.0-or-later",
    "AGPL-3.0",
    "GPL-3.0-or-later",
    "GPL-3.0",
    "LGPL-3.0-or-later",
    "MPL-2.0",
    "MIT",
    "MIT-0",
    "Apache-2.0",
    "Apache-2.0-WITH-LLVM-exception",
    "BSD-2-Clause",
    "BSD-3-Clause",
    "ISC",
    "Zlib",
    "BSL-1.0",
    "Unicode-3.0",
    "OFL-1.1",
    "CC0-1.0",
    "CC-BY-4.0",
    "Unlicense",
];

/// 入口：解析子命令 → 分发 → 统一错误处理。
///
/// 用 `ExitCode` 而不是 `std::process::exit`：后者会跳过析构与缓冲刷新，而且返回值
/// 能让 `ci()` 的失败在 shell 里正确传播成非零。错误统一用 `{error:#}`（anyhow 的
/// alternate 格式）打印**完整因果链**，因为 xtask 的错误几乎总是「cargo/cmake 失败 →
/// 为什么失败」，只打最外层没有任何诊断价值。
fn main() -> ExitCode {
    let matches = cli().get_matches();
    let Some((name, _)) = matches.subcommand() else {
        // `subcommand_required(true)` 时 clap 已退出；这里只是类型上的兜底。
        return ExitCode::FAILURE;
    };
    let Some(command) = subcommand_of(name) else {
        eprintln!("xtask: 未知子命令 {name}");
        return ExitCode::FAILURE;
    };
    let result = match command {
        Xtask::Layers => layers(),
        Xtask::Ci => ci(),
        Xtask::Licenses => licenses(),
        Xtask::Assets => assets(),
        Xtask::Version => version(),
        Xtask::Parity => {
            let update = matches
                .subcommand_matches("parity")
                .is_some_and(|matches| matches.get_flag("update"));
            parity::run(&workspace_root(), update)
        }
        Xtask::E2e => e2e::run(&workspace_root()),
        Xtask::Package => {
            let version = matches
                .subcommand_matches("package")
                .and_then(|matches| matches.get_one::<String>("version"))
                .cloned()
                .unwrap_or_else(|| env!("CARGO_PKG_VERSION").to_owned());
            package::run(&workspace_root(), &version)
        }
        Xtask::StageAural => stage_aural::run(&workspace_root()),
        Xtask::StageWide => stage_wide::run(&workspace_root()),
        Xtask::StageLex => stage_lex::run(&workspace_root()),
        Xtask::StageDly8 => stage_dly8::run(&workspace_root()),
        Xtask::StagePlay => stage_play::run(&workspace_root()),
        Xtask::StageMapping => stage_mapping::run(&workspace_root()),
        Xtask::StageSpectrum => stage_spectrum::run(&workspace_root()),
        Xtask::StageEq => stage_eq::run(&workspace_root()),
        Xtask::StageMaximizer => stage_maximizer::run(&workspace_root()),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("xtask: {error:#}");
            ExitCode::FAILURE
        }
    }
}

/// workspace 根目录 = 本 crate 清单目录的上一级（`xtask/` 的父目录）。
///
/// 用编译期常量 `CARGO_MANIFEST_DIR` 而不是 `std::env::current_dir()`：xtask 可能在
/// 任何目录被调用（在子目录里跑 `cargo xtask`、CI 脚本 cd 到别处），把路径钉在编译期
/// 才能保证 `cargo_metadata` 永远找对 `Cargo.toml`。`map_or_else` 的兜底分支理论上
/// 走不到（xtask 一定在 workspace 里），存在只是为了不写 `unwrap`。
fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .map_or_else(|| PathBuf::from("."), Path::to_path_buf)
}

/// 跑 `cargo metadata` 并把 JSON 解析出来。
///
/// `full = false` 时加 `--no-deps`：分层 / 许可证检查只需要 workspace 成员，
/// 省掉解析上百个依赖的时间。始终带 `CARGO_NET_OFFLINE=true`——门禁不该偷偷联网，
/// 与 `cargo_step` 同一约定（缺依赖时应该显式失败，而不是在 CI 里静默拉包）。
fn cargo_metadata(root: &Path, full: bool) -> anyhow::Result<Value> {
    let mut command = Command::new("cargo");
    command
        .arg("metadata")
        .arg("--format-version")
        .arg("1")
        .arg("--manifest-path")
        .arg(root.join("Cargo.toml"))
        .env("CARGO_NET_OFFLINE", "true");
    if !full {
        command.arg("--no-deps");
    }
    let output = command.output().context("无法运行 cargo metadata")?;
    ensure!(
        output.status.success(),
        "cargo metadata 失败：{}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).context("cargo metadata 的输出不是合法 JSON")
}

fn layer_of(name: &str) -> Option<u8> {
    LAYERS
        .iter()
        .find(|(candidate, _)| *candidate == name)
        .map(|(_, layer)| *layer)
}

/// `cargo xtask layers`：校验依赖方向（`AGENTS.md` 硬规则 1）。
///
/// 两件事：① 每个 workspace 成员都必须在 `LAYERS` 里登记——新加 crate 忘了登记会直接
/// 失败，逼着人明确它属于哪一层；② 沿 `resolve.nodes` 遍历实际解析出的依赖边，要求
/// `dep_layer < own_layer`。只检查 workspace 内部依赖，第三方 crate 没有层号、直接跳过。
///
/// 失败信息里带 `(Lx) → (Ly)` 的层号，因为「谁依赖了谁」在跨 crate 场景下光看名字
/// 不够直观。注意这里用 `full = true`：`--no-deps` 时 `resolve` 里没有依赖边。
fn layers() -> anyhow::Result<()> {
    let root = workspace_root();
    let metadata = cargo_metadata(&root, true)?;

    let packages = metadata["packages"]
        .as_array()
        .context("cargo metadata 缺少 packages")?;
    let mut names_by_id: BTreeMap<String, String> = BTreeMap::new();
    for package in packages {
        let id = package["id"].as_str().unwrap_or_default().to_owned();
        let name = package["name"].as_str().unwrap_or_default().to_owned();
        names_by_id.insert(id, name);
    }

    let members = metadata["workspace_members"]
        .as_array()
        .context("cargo metadata 缺少 workspace_members")?;
    for member in members {
        let id = member.as_str().unwrap_or_default();
        let name = names_by_id
            .get(id)
            .with_context(|| format!("未知的 workspace 成员 id：{id}"))?;
        ensure!(
            layer_of(name).is_some(),
            "{name} 未在 xtask 的 LAYERS 表里登记"
        );
    }

    let nodes = metadata["resolve"]["nodes"]
        .as_array()
        .context("cargo metadata 缺少 resolve.nodes")?;
    for node in nodes {
        let id = node["id"].as_str().unwrap_or_default();
        let Some(name) = names_by_id.get(id) else {
            continue;
        };
        let Some(own_layer) = layer_of(name) else {
            continue;
        };
        let deps = node["deps"].as_array().context("resolve.node 缺少 deps")?;
        for dep in deps {
            let dep_id = dep["pkg"].as_str().unwrap_or_default();
            let Some(dep_name) = names_by_id.get(dep_id) else {
                continue;
            };
            let Some(dep_layer) = layer_of(dep_name) else {
                continue;
            };
            ensure!(
                dep_layer < own_layer,
                "{name} (L{own_layer}) 依赖了 {dep_name} (L{dep_layer})；只允许向下依赖"
            );
        }
    }

    println!("layers: {} 个 crate 的分层检查通过", members.len());
    Ok(())
}

/// 判断一条 SPDX 许可证表达式是否与 AGPL-3.0-or-later 兼容。
///
/// 做法是「拆括号 → 按 `/` 与空白切词 → 丢掉 OR/AND/WITH → 命中白名单任一项即通过」。
/// 这是**故意宽松**的：`MIT OR Apache-2.0` 只要有一支兼容就够（双许可项目通常允许选
/// AGPL 兼容的那一支），`WITH` 后面的例外条款（如 LLVM exception）不改变主证的性质。
/// 代价是 `GPL-3.0-only AND MIT` 这种「必须同时满足」的表达式会被判成通过；这类组合在
/// Cargo 生态里极少，真出现时由人工 review 兜底，而不是把门禁写成半吊子 SPDX 解析器。
fn license_allowed(expression: &str) -> bool {
    let normalized = expression.replace(['(', ')'], " ");
    normalized
        .split(|c: char| c == '/' || c.is_whitespace())
        .filter(|token| !token.is_empty() && *token != "OR" && *token != "AND" && *token != "WITH")
        .any(|token| ALLOWED_LICENSES.contains(&token))
}

/// `cargo xtask licenses`：检查所有依赖（含传递依赖）的许可证是否与 AGPL 兼容。
///
/// 用 `full = true` 拿全量依赖。`license` 字段为空也判失败：Rust 生态里确实有
/// 不写 license 字段的 crate，那属于「来源不明」，必须人工补登，不能默认放行。
/// 收集全部违规项后一次报出，避免「修一个又冒一个」的挤牙膏。
fn licenses() -> anyhow::Result<()> {
    let root = workspace_root();
    let metadata = cargo_metadata(&root, true)?;
    let packages = metadata["packages"]
        .as_array()
        .context("cargo metadata 缺少 packages")?;

    let mut rejected: Vec<String> = Vec::new();
    let mut checked = 0_usize;
    for package in packages {
        let name = package["name"].as_str().unwrap_or("?");
        let version = package["version"].as_str().unwrap_or("?");
        let license = package["license"].as_str().unwrap_or_default();
        checked += 1;
        if !license_allowed(license) {
            rejected.push(format!("{name} {version}: {license}"));
        }
    }

    ensure!(
        rejected.is_empty(),
        "以下依赖的许可证不与 AGPL-3.0-or-later 兼容：\n  {}",
        rejected.join("\n  ")
    );

    println!("licenses: {checked} 个包的许可证检查通过");
    Ok(())
}

/// 递归遍历目录，把每个文件的绝对路径交给回调（遇到子目录就继续深入）。
///
/// 传 `&mut dyn FnMut` 而不是返回 `Vec<PathBuf>`：`assets` 只需要边遍历边比对
/// ATTRIBUTION.md，没必要先把整棵树收进内存。注意 `path.is_dir()` 会跟随符号链接——
/// 资产目录里若有指向树外的链接，这里会跟过去；当前仓库没有这种用法，改资产结构时留意。
fn walk_files(dir: &Path, visit: &mut dyn FnMut(&Path)) -> anyhow::Result<()> {
    for entry in
        std::fs::read_dir(dir).with_context(|| format!("无法读取目录 {}", dir.display()))?
    {
        let entry = entry?;
        let path = entry.path();
        if path.is_dir() {
            walk_files(&path, visit)?;
        } else {
            visit(&path);
        }
    }
    Ok(())
}

/// `cargo xtask assets`：校验 `assets/` 里每个文件都在 `ATTRIBUTION.md` 里有记录。
///
/// 判据是「路径字符串出现在 ATTRIBUTION.md 里」（反斜杠统一成 `/`），不做 Markdown
/// 解析：登记表是人写的表格，格式并不固定，按子串匹配已经足够拦住「拷进来就忘」。
/// `assets/` 不存在时打印跳过——M4 之前仓库里确实没有资产，那不是违规。
fn assets() -> anyhow::Result<()> {
    let root = workspace_root();
    let dir = root.join("assets");
    if !dir.is_dir() {
        println!("assets/: 目录不存在，跳过（M4 起才有图标与字体）");
        return Ok(());
    }

    let attribution_path = root.join("ATTRIBUTION.md");
    let attribution = std::fs::read_to_string(&attribution_path).with_context(|| {
        format!(
            "assets/ 存在但缺少 {}；每个资产都必须登记",
            attribution_path.display()
        )
    })?;

    let mut count = 0_usize;
    let mut missing: Vec<String> = Vec::new();
    let mut visit = |path: &Path| {
        count += 1;
        let relative = path
            .strip_prefix(&root)
            .unwrap_or(path)
            .to_string_lossy()
            .replace('\\', "/");
        if !attribution.contains(&relative) {
            missing.push(relative);
        }
    };
    walk_files(&dir, &mut visit)?;

    ensure!(
        missing.is_empty(),
        "以下资产未在 ATTRIBUTION.md 登记：\n  {}",
        missing.join("\n  ")
    );

    println!("assets: {count} 个文件已登记");
    Ok(())
}

/// 跑一条 `cargo` 子命令，工作目录固定为 workspace 根、强制离线。
///
/// 先打印 `$ cargo ...` 再执行：CI 日志里「跑到哪一步了」是排查超时/失败的第一信息。
/// 用 `status()`（继承 stdio）而不是 `output()`：`cargo test` 的进度与失败输出要让
/// 人直接看到，收集成字符串再打印反而会丢掉实时性和颜色。
fn cargo_step(root: &Path, args: &[&str]) -> anyhow::Result<()> {
    println!("$ cargo {}", args.join(" "));
    let status = Command::new("cargo")
        .args(args)
        .current_dir(root)
        .env("CARGO_NET_OFFLINE", "true")
        .status()
        .with_context(|| format!("无法运行 cargo {}", args.join(" ")))?;
    ensure!(status.success(), "cargo {} 失败", args.join(" "));
    Ok(())
}

/// `cargo xtask ci`：把全部门禁按固定顺序跑一遍。
///
/// 顺序是刻意的，不能随便换：
/// 1. `fmt --check` / `clippy -D warnings` / `test`：纯 Rust 层面，最快，先失败先修；
/// 2. `parity` + 九个 `stage-*`：需要 `reference/dfx-ref`（cmake + g++），最慢，
///    放在单元测试之后——对拍失败通常意味着「参考侧或移植侧要定性」，人要先看到
///    Rust 层测试是绿的，才不会被噪声带偏；
/// 3. `e2e`：真起 PipeWire 实例，最重、最依赖环境，放对拍之后；
/// 4. `layers` / `licenses` / `assets`：纯元数据检查，秒级，放在重活后面收尾；
/// 5. `package::check`：只做静态检查（不构建二进制），保证交付描述没漂。
///
/// `VOXFICERE_SKIP_PARITY` 会跳过 2 里的全部对拍（parity + stage-*），是 ADR-0013
/// 「缺工具链显式失败」的唯一例外，给没装 cmake/g++ 的环境用。**代价很大**：跳过之后
/// 这次 ci 只证明「Rust 代码能编、测试过、分层/合规/资产没问题」，不证明与 C++ 参考
/// 逐样本一致——DSP 改动在这类运行里完全不设防，正式提交前不要带这个变量。
fn ci() -> anyhow::Result<()> {
    let root = workspace_root();
    cargo_step(&root, &["fmt", "--all", "--check"])?;
    cargo_step(
        &root,
        &[
            "clippy",
            "--workspace",
            "--all-targets",
            "--",
            "-D",
            "warnings",
        ],
    )?;
    cargo_step(&root, &["test", "--workspace"])?;
    // 对拍需要 cmake + g++；显式跳过时给出提示而不是静默略过。
    if std::env::var_os("VOXFICERE_SKIP_PARITY").is_some() {
        println!("parity: 按 VOXFICERE_SKIP_PARITY 跳过（参考实现需要 cmake + g++）");
    } else {
        parity::run(&root, false)?;
        stage_aural::run(&root)?;
        stage_wide::run(&root)?;
        stage_lex::run(&root)?;
        stage_eq::run(&root)?;
        stage_maximizer::run(&root)?;
        stage_dly8::run(&root)?;
        stage_play::run(&root)?;
        stage_spectrum::run(&root)?;
        stage_mapping::run(&root)?;
    }
    e2e::run(&root)?;
    layers()?;
    licenses()?;
    assets()?;
    package::check(&root)?;
    println!("ci: 全部门禁通过");
    Ok(())
}

/// 打印版本与许可证：仓库的「单一出口」。
///
/// 版本号来自本 crate 的 `CARGO_PKG_VERSION`（workspace 统一 `version.workspace = true`），
/// 许可证写死 AGPL-3.0-or-later 与 SPDX 头一致。`package.rs` 打 .deb 时也走 workspace
/// 版本，所以这里是「包版本从哪来」的可核对点——两处不一致就是打包元数据漂移。
fn version() -> anyhow::Result<()> {
    println!("voxficere {}", env!("CARGO_PKG_VERSION"));
    println!("license AGPL-3.0-or-later");
    Ok(())
}
