//! GitHub Copilot 账号 Tauri 命令：设备码授权、扫描本机导入、粘贴令牌导入与额度刷新。

use crate::state::AppState;
use nexus_copilot::{
    CopilotAccount, CopilotDevicePollStatus, CopilotDeviceSession, CopilotImportReport,
};
use nexus_core::Result;
use tauri::State;

#[tauri::command]
pub fn copilot_list(state: State<'_, AppState>) -> Result<Vec<CopilotAccount>> {
    state.copilot.list()
}

#[tauri::command]
pub async fn copilot_device_start(
    state: State<'_, AppState>,
    enterprise_host: Option<String>,
) -> Result<CopilotDeviceSession> {
    state
        .copilot
        .start_device_login(enterprise_host.as_deref())
        .await
}

#[tauri::command]
pub async fn copilot_device_poll(
    state: State<'_, AppState>,
    session_id: String,
    note: Option<String>,
    auto_channel: Option<bool>,
) -> Result<CopilotDevicePollStatus> {
    let out = state.copilot.poll_device_login(&session_id, note).await?;
    if auto_channel.unwrap_or(true) {
        if let CopilotDevicePollStatus::Complete { ref account } = out {
            let _ = state
                .gateway
                .ensure_accounts_in_default_channel("copilot", &[account.id.as_str().to_string()]);
        }
    }
    Ok(out)
}

#[tauri::command]
pub async fn copilot_import_local(
    state: State<'_, AppState>,
    auto_channel: Option<bool>,
) -> Result<CopilotImportReport> {
    let report = state.copilot.scan_local_sessions().await?;
    if auto_channel.unwrap_or(true) && !report.imported.is_empty() {
        let ids: Vec<String> = report
            .imported
            .iter()
            .map(|a| a.id.as_str().to_string())
            .collect();
        let _ = state
            .gateway
            .ensure_accounts_in_default_channel("copilot", &ids);
    }
    Ok(report)
}

#[tauri::command]
pub async fn copilot_import(
    state: State<'_, AppState>,
    text: String,
    enterprise_host: Option<String>,
    label: Option<String>,
    note: Option<String>,
    auto_channel: Option<bool>,
) -> Result<CopilotAccount> {
    let acct = state
        .copilot
        .import_token_or_json(&text, enterprise_host.as_deref(), label, note)
        .await?;
    if auto_channel.unwrap_or(true) {
        let _ = state
            .gateway
            .ensure_accounts_in_default_channel("copilot", &[acct.id.as_str().to_string()]);
    }
    Ok(acct)
}

#[tauri::command]
pub async fn copilot_refresh_quota(
    state: State<'_, AppState>,
    id: String,
) -> Result<CopilotAccount> {
    state.copilot.refresh_quota(&id).await
}

#[tauri::command]
pub fn copilot_remove(state: State<'_, AppState>, id: String) -> Result<()> {
    let label = state.copilot.get(&id).ok().map(|a| a.label);
    state.copilot.remove(&id)?;
    state
        .gateway
        .forget_account("copilot", &id, label.as_deref().unwrap_or(""));
    Ok(())
}

#[tauri::command]
pub fn copilot_set_enabled(
    state: State<'_, AppState>,
    id: String,
    enabled: bool,
) -> Result<CopilotAccount> {
    state.copilot.set_enabled(&id, enabled)
}

#[tauri::command]
pub fn copilot_set_note(
    state: State<'_, AppState>,
    id: String,
    note: Option<String>,
) -> Result<CopilotAccount> {
    state.copilot.update_note(&id, note)
}
