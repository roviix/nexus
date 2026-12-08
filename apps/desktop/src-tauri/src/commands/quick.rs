//! Amazon Quick 账号 Tauri 命令：浏览器授权、扫描本机会话、JSON 导入与额度刷新。

use crate::state::AppState;
use nexus_core::Result;
use nexus_quick::{QuickAccount, QuickImportReport, QuickLoginPollStatus, QuickLoginSession};
use tauri::State;

#[tauri::command]
pub fn quick_list(state: State<'_, AppState>) -> Result<Vec<QuickAccount>> {
    state.quick.list()
}

#[tauri::command]
pub async fn quick_login_start(state: State<'_, AppState>) -> Result<QuickLoginSession> {
    state.quick.start_browser_login().await
}

#[tauri::command]
pub async fn quick_login_poll(
    state: State<'_, AppState>,
    session_id: String,
    note: Option<String>,
    auto_channel: Option<bool>,
) -> Result<QuickLoginPollStatus> {
    let out = state.quick.poll_browser_login(&session_id, note).await?;
    if auto_channel.unwrap_or(true) {
        if let QuickLoginPollStatus::Complete { ref account } = out {
            let _ = state
                .gateway
                .ensure_accounts_in_default_channel("quick", &[account.id.as_str().to_string()]);
        }
    }
    Ok(out)
}

#[tauri::command]
pub async fn quick_import_local(
    state: State<'_, AppState>,
    auto_channel: Option<bool>,
) -> Result<QuickImportReport> {
    let report = state.quick.scan_local_sessions().await?;
    if auto_channel.unwrap_or(true) && !report.imported.is_empty() {
        let ids: Vec<String> = report
            .imported
            .iter()
            .map(|a| a.id.as_str().to_string())
            .collect();
        let _ = state
            .gateway
            .ensure_accounts_in_default_channel("quick", &ids);
    }
    Ok(report)
}

#[tauri::command]
pub async fn quick_import(
    state: State<'_, AppState>,
    text: String,
    note: Option<String>,
    auto_channel: Option<bool>,
) -> Result<QuickAccount> {
    let acct = state.quick.import_json(&text, note).await?;
    if auto_channel.unwrap_or(true) {
        let _ = state
            .gateway
            .ensure_accounts_in_default_channel("quick", &[acct.id.as_str().to_string()]);
    }
    Ok(acct)
}

#[tauri::command]
pub async fn quick_refresh_quota(state: State<'_, AppState>, id: String) -> Result<QuickAccount> {
    state.quick.refresh_quota(&id).await
}

#[tauri::command]
pub fn quick_remove(state: State<'_, AppState>, id: String) -> Result<()> {
    let label = state.quick.get(&id).ok().map(|a| a.label);
    state.quick.remove(&id)?;
    state
        .gateway
        .forget_account("quick", &id, label.as_deref().unwrap_or(""));
    Ok(())
}

#[tauri::command]
pub fn quick_set_enabled(
    state: State<'_, AppState>,
    id: String,
    enabled: bool,
) -> Result<QuickAccount> {
    state.quick.set_enabled(&id, enabled)
}

#[tauri::command]
pub fn quick_set_note(
    state: State<'_, AppState>,
    id: String,
    note: Option<String>,
) -> Result<QuickAccount> {
    state.quick.update_note(&id, note)
}
