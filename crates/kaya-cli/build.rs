// build.rs: 把 repo 根 `public/locales/` 复制到 `crates/kaya-cli/locales/`,
// 给 rust-i18n 宏 `i18n!("locales", ...)` 在编译期消费。
//
// 为什么不在源文件直接 read `../../public/locales/`?
//   - rust-i18n 宏期望在 crate 目录下有一个 `locales/` 目录
//   - 把 `../../public/locales/` 写进宏路径会让路径依赖 workspace 布局,
//     改 root 改名就破
//   - 复制到 crate 本地后,宏 `i18n!("locales", ...)` 工作方式跟文档示例一致
//
// 触发:`cargo:rerun-if-changed=../../public/locales` —— catalog 改了重跑。
// 失败:源目录缺失 → panic。CI 在 mono-repo layout 下永远有源目录。

use std::{fs, path::Path};

fn main() {
    let src = Path::new("../../public/locales");
    let dst = Path::new("locales");

    println!("cargo:rerun-if-changed=../../public/locales");
    println!("cargo:rerun-if-changed=build.rs");

    if !src.exists() {
        panic!(
            "[i18n build.rs] source dir {:?} missing — kaya-cli must be built from a \
             workspace where `public/locales/` exists at the repo root. Check that \
             you didn't move the crate or rename the public/ dir.",
            src
        );
    }

    // 清理旧目标(避免 stale namespace 在 cargo 增量编译时残留)
    if dst.exists() {
        fs::remove_dir_all(dst).expect("clean dst");
    }
    fs::create_dir_all(dst).expect("create dst");
    copy_dir_convert(src, dst).expect("copy + convert locales");
}

/// 递归 copy `src` → `dst`,把每个 `.json` 转成同名 `.yml`(rust-i18n 默认 YAML)。
/// 非 `.json` 文件原样 copy(留给未来扩展)。
fn copy_dir_convert(src: &Path, dst: &Path) -> anyhow::Result<()> {
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        let from = entry.path();
        let file_name = entry.file_name();
        let to = dst.join(&file_name);
        if from.is_dir() {
            fs::create_dir_all(&to)?;
            copy_dir_convert(&from, &to)?;
        } else if from.extension().and_then(|s| s.to_str()) == Some("json") {
            // 转译 .json → .yml
            let json_text = fs::read_to_string(&from)?;
            let yaml_value: serde_yaml::Value = serde_json::from_str(&json_text)?;
            let yaml_text = serde_yaml::to_string(&yaml_value)?;
            let mut to_yml = to.clone();
            to_yml.set_extension("yml");
            fs::write(&to_yml, yaml_text)?;
        } else {
            fs::copy(&from, &to)?;
        }
    }
    Ok(())
}
