/*
 * tokensbyte opensource
 * (c) 2026 tokensbyte.ai
 * @copyright      Copyright netbcloud/wstianxia
 * @license        MIT (https://www.tokensbyte.ai/)
 */

use std::path::Path;

fn main() {
// 自动检测插件文件/目录的存在性，实现代码级别的解耦和优雅降级
    // Paths may be a single `.rs` file or a plugin directory (`mod.rs` inside).
    let optional_plugins = vec![
        ("src/api/plugins/redemptions", "plugin_redemptions"),
        ("src/models/redemption.rs", "plugin_redemptions_model"),
        ("src/api/plugins/finance", "plugin_finance"),
        ("src/api/plugins/team_marketing", "plugin_team_marketing"),
        ("src/services/payment", "plugin_payment"),
        ("src/api/plugins/pay", "plugin_pay"),
    ];

    for (path_str, cfg_name) in optional_plugins {
        let path = Path::new(path_str);
        // 注册自定义的条件编译配置名，消除新版 rustc 编译时的未识别警告
        println!("cargo:rustc-check-cfg=cfg({})", cfg_name);
        if path.exists() {
            println!("cargo:rustc-cfg={}", cfg_name);
        }
        // 让 cargo 在文件出现或删除时重新运行 build.rs
        println!("cargo:rerun-if-changed={}", path_str);
    }
}
