//! Trae 账号 Tauri 命令：浏览器授权、扫描本机导入、JSON/回调链接导入、额度刷新与每日签到。

use crate::state::AppState;
use nexus_core::Result;
use nexus_trae::{
    TraeAccount, TraeBackend, TraeImportReport, TraeLoginPollStatus, TraeLoginSession,
};
use tauri::State;

#[tauri::command]
pub fn trae_list(state: State<'_, AppState>) -> Result<Vec<TraeAccount>> {
    state.trae.list()
}

#[tauri::command]
pub async fn trae_login_start(
    state: State<'_, AppState>,
    backend: Option<String>,
    enterprise: Option<bool>,
) -> Result<TraeLoginSession> {
    let b = backend
        .as_deref()
        .map(TraeBackend::from_raw)
        .unwrap_or(TraeBackend::Domestic);
    state
        .trae
        .start_browser_login(b, enterprise.unwrap_or(false))
        .await
}

#[tauri::command]
pub async fn trae_login_poll(
    state: State<'_, AppState>,
    session_id: String,
    note: Option<String>,
    auto_channel: Option<bool>,
) -> Result<TraeLoginPollStatus> {
    let out = state.trae.poll_browser_login(&session_id, note).await?;
    if auto_channel.unwrap_or(true) {
        if let TraeLoginPollStatus::Complete { ref account } = out {
            let _ = state
                .gateway
                .ensure_accounts_in_default_channel("trae", &[account.id.as_str().to_string()]);
        }
    }
    Ok(out)
}

#[tauri::command]
pub async fn trae_import_local(
    state: State<'_, AppState>,
    auto_channel: Option<bool>,
) -> Result<TraeImportReport> {
    let report = state.trae.scan_local_sessions().await?;
    if auto_channel.unwrap_or(true) && !report.imported.is_empty() {
        let ids: Vec<String> = report
            .imported
            .iter()
            .map(|a| a.id.as_str().to_string())
            .collect();
        let _ = state
            .gateway
            .ensure_accounts_in_default_channel("trae", &ids);
    }
    Ok(report)
}

#[tauri::command]
pub async fn trae_import(
    state: State<'_, AppState>,
    text: String,
    backend: Option<String>,
    note: Option<String>,
    auto_channel: Option<bool>,
) -> Result<TraeAccount> {
    let b = backend.as_deref().map(TraeBackend::from_raw);
    let acct = state.trae.import_json(&text, b, note).await?;
    if auto_channel.unwrap_or(true) {
        let _ = state
            .gateway
            .ensure_accounts_in_default_channel("trae", &[acct.id.as_str().to_string()]);
    }
    Ok(acct)
}

#[tauri::command]
pub async fn trae_refresh_quota(state: State<'_, AppState>, id: String) -> Result<TraeAccount> {
    state.trae.refresh_quota(&id).await
}

#[tauri::command]
pub async fn trae_checkin(state: State<'_, AppState>, id: String) -> Result<TraeAccount> {
    state.trae.checkin(&id).await
}

#[tauri::command]
pub fn trae_remove(state: State<'_, AppState>, id: String) -> Result<()> {
    let label = state.trae.get(&id).ok().map(|a| a.label);
    state.trae.remove(&id)?;
    state
        .gateway
        .forget_account("trae", &id, label.as_deref().unwrap_or(""));
    Ok(())
}

#[tauri::command]
pub fn trae_set_enabled(
    state: State<'_, AppState>,
    id: String,
    enabled: bool,
) -> Result<TraeAccount> {
    state.trae.set_enabled(&id, enabled)
}

#[tauri::command]
pub fn trae_set_note(
    state: State<'_, AppState>,
    id: String,
    note: Option<String>,
) -> Result<TraeAccount> {
    state.trae.update_note(&id, note)
}
