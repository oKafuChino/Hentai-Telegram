use ht_tg_api::{BotCommandDef, TgClient};
use std::collections::BTreeSet;
use tracing::warn;

pub const COMMANDS: &[(&str, &str)] = &[
    ("start", "启动并查看使用说明"),
    ("help", "使用帮助与指令说明"),
    ("check", "检查漫画信息：/check 123456"),
    ("jm", "下载并发布到频道：/jm 123456"),
    ("ex", "下载 ExHentai 画廊：/ex 链接"),
    ("eh", "下载公开 E-Hentai 画廊：/eh 链接"),
    ("nh", "下载 nHentai 画廊：/nh 123456"),
    ("batch", "批量下载：/batch 后每行一个 ID 或链接"),
    ("panel", "打开 Mini App 管理面板"),
    ("rp", "重新生成 Telegraph 页面：/rp 123456"),
    ("del", "删除指定漫画：/del 123456"),
    ("list", "导出所有在库漫画 Excel 表格（调试）"),
    ("delall", "移除在库的所有内容（调试）"),
    ("tasks", "查看当前任务列表"),
    ("cancel", "取消任务：/cancel 任务ID"),
    ("retry", "重试任务：/retry 任务ID"),
    ("channel", "检查目标频道状态与权限"),
    ("status", "查看系统运行状态"),
    ("nodes", "查看下载节点状态"),
    ("logs", "查看最近系统日志"),
    ("storage", "查看/设置多库共用与主备存储"),
    ("sync", "一键同步漫画库元数据与图片文件"),
    ("pull", "从云端存储拉取所有漫画文件到本地"),
    ("backup", "备份漫画库到主用及备用存储"),
    ("restore", "从主用/备用/指定存储恢复漫画库"),
    ("update", "检查更新并自动重启机器人"),
];

pub async fn configure_commands(tg: &TgClient) {
    let defs: Vec<BotCommandDef> = COMMANDS
        .iter()
        .map(|(cmd, desc)| BotCommandDef {
            command: (*cmd).to_string(),
            description: (*desc).to_string(),
        })
        .collect();
    for scope in ["default", "all_group_chats"] {
        if let Err(e) = tg.delete_my_commands(scope).await {
            warn!(scope = scope, error = %e, "clear_commands_failed");
        }
    }
    if let Err(e) = tg.set_my_commands(&defs, "all_private_chats").await {
        warn!(error = %e, "configure_commands_failed");
    }
}

pub async fn configure_menu_buttons(tg: &TgClient, allowed: &BTreeSet<i64>, miniapp_url: &str) {
    let url = miniapp_url.trim();
    for &uid in allowed {
        let wa = if url.is_empty() {
            None
        } else {
            Some(("管理面板", url))
        };
        if let Err(e) = tg.set_chat_menu_button(uid, wa).await {
            warn!(user_id = uid, error = %e, "configure_menu_button_failed");
        }
    }
}
