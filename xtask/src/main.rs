// SPDX-License-Identifier: AGPL-3.0-or-later
//! 仓库门禁与工程脚本。
//!
//! 与 soundcraft / photocraft 的做法一致：工具链的规则不靠人记，靠 `cargo xtask`。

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
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Xtask {
    /// 校验 crate 分层只向下依赖。
    Layers,
    /// 跑全部本地门禁（fmt + clippy + test + layers + licenses + assets）。
    Ci,
    /// 校验依赖许可证与 AGPL-3.0-or-later 兼容。
    Licenses,
    /// 校验第三方资产都在 ATTRIBUTION.md 登记。
    Assets,
    /// 打印版本信息。
    Version,
    /// golden 对拍（依赖 reference/dfx-ref，M2 起可用）。
    Parity,
    /// 私有 PipeWire 实例里的端到端测试。
    E2e,
    /// 打 Debian 包（release 构建 + dpkg-deb）。
    Package,
    /// EQ 模块级对拍：Rust `GraphicEq` 对 `dfx-ref --stage eq`。
    StageAural,
    StageWide,
    StageLex,
    /// 只跑 Dly8 模块对拍
    StageDly8,
    StagePlay,
    StageMapping,
    StageSpectrum,
    StageEq,
    StageMaximizer,
}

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

fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .map_or_else(|| PathBuf::from("."), Path::to_path_buf)
}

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

fn license_allowed(expression: &str) -> bool {
    let normalized = expression.replace(['(', ')'], " ");
    normalized
        .split(|c: char| c == '/' || c.is_whitespace())
        .filter(|token| !token.is_empty() && *token != "OR" && *token != "AND" && *token != "WITH")
        .any(|token| ALLOWED_LICENSES.contains(&token))
}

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

fn version() -> anyhow::Result<()> {
    println!("voxficere {}", env!("CARGO_PKG_VERSION"));
    println!("license AGPL-3.0-or-later");
    Ok(())
}
