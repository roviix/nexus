//! 腾讯 WorkBuddy / CodeBuddy 账号 Tauri 命令：列表、浏览器登录、扫描本机导入、JSON 导入与套餐余量刷新。

use crate::state::AppState;
use nexus_core::Result;
use nexus_workbuddy::{
    WorkbuddyAccount, WorkbuddyBackend, WorkbuddyImportReport, WorkbuddyLoginSession,
};
use tauri::State;

#[tauri::command]
pub fn workbuddy_list(state: State<'_, AppState>) -> Result<Vec<WorkbuddyAccount>> {
    state.workbuddy.list()
}

#[tauri::command]
pub async fn workbuddy_import_json(
    state: State<'_, AppState>,
    text: String,
    backend: Option<String>,
    note: Option<String>,
    auto_channel: Option<bool>,
) -> Result<WorkbuddyAccount> {
    let hint = backend.as_deref().map(WorkbuddyBackend::parse);
    let imported = state.workbuddy.import_json(&text, hint, note)?;
    let _ = state.workbuddy.refresh_account(imported.id.as_str()).await;
    let account = state.workbuddy.get(&imported.id).unwrap_or(imported);
    if auto_channel.unwrap_or(true) {
        let _ = state
            .gateway
            .ensure_accounts_in_default_channel("workbuddy", &[account.id.as_str().to_string()]);
    }
    Ok(account)
}

#[tauri::command]
pub fn workbuddy_import_local(
    state: State<'_, AppState>,
    auto_channel: Option<bool>,
) -> Result<WorkbuddyImportReport> {
    let report = state.workbuddy.import_local(&state.home_dir)?;
    if auto_channel.unwrap_or(true) && !report.accounts.is_empty() {
        let ids: Vec<String> = report
            .accounts
            .iter()
            .map(|a| a.id.as_str().to_string())
            .collect();
        let _ = state
            .gateway
            .ensure_accounts_in_default_channel("workbuddy", &ids);
    }
    Ok(report)
}

#[tauri::command]
pub async fn workbuddy_login_start(
    state: State<'_, AppState>,
    backend: Option<String>,
) -> Result<WorkbuddyLoginSession> {
    let region = backend
        .as_deref()
        .map(WorkbuddyBackend::parse)
        .unwrap_or(WorkbuddyBackend::Domestic);
    state.workbuddy.begin_login(region).await
}

#[tauri::command]
pub async fn workbuddy_login_poll(
    state: State<'_, AppState>,
    session_id: String,
    note: Option<String>,
    auto_channel: Option<bool>,
) -> Result<WorkbuddyLoginSession> {
    let out = state.workbuddy.poll_login(&session_id, note).await?;
    if auto_channel.unwrap_or(true) {
        if let Some(ref acct) = out.account {
            let _ = state
                .gateway
                .ensure_accounts_in_default_channel("workbuddy", &[acct.id.as_str().to_string()]);
        }
    }
    Ok(out)
}

#[tauri::command]
pub async fn workbuddy_refresh_quota(
    state: State<'_, AppState>,
    id: String,
) -> Result<WorkbuddyAccount> {
    state.workbuddy.refresh_account(&id).await
}

#[tauri::command]
pub fn workbuddy_remove(state: State<'_, AppState>, id: String) -> Result<()> {
    let label = state
        .workbuddy
        .list()?
        .into_iter()
        .find(|a| a.id.as_str() == id)
        .map(|a| a.label);
    state.workbuddy.remove(&id)?;
    state
        .gateway
        .forget_account("workbuddy", &id, label.as_deref().unwrap_or(""));
    Ok(())
}

#[tauri::command]
pub fn workbuddy_set_enabled(
    state: State<'_, AppState>,
    id: String,
    enabled: bool,
) -> Result<WorkbuddyAccount> {
    state.workbuddy.set_enabled(&id, enabled)
}

#[tauri::command]
pub fn workbuddy_set_note(
    state: State<'_, AppState>,
    id: String,
    note: Option<String>,
) -> Result<WorkbuddyAccount> {
    state.workbuddy.set_note(&id, note)
}
