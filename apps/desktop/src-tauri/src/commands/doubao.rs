//! 豆包工作账号 Tauri 命令：列表、Cookie 导入、手机豆包扫码登录、额度查询与每日签到。

use crate::state::AppState;
use nexus_core::Result;
use nexus_doubao::{DoubaoAccount, DoubaoCheckinResult, DoubaoImportReport, DoubaoQrSession};
use tauri::State;

#[tauri::command]
pub fn doubao_list(state: State<'_, AppState>) -> Result<Vec<DoubaoAccount>> {
    state.doubao.list()
}

#[tauri::command]
pub fn doubao_import(
    state: State<'_, AppState>,
    cookie: String,
    display_name: Option<String>,
    note: Option<String>,
    auto_channel: Option<bool>,
) -> Result<DoubaoAccount> {
    let account = state.doubao.import_cookie(&cookie, display_name, note)?;
    if auto_channel.unwrap_or(true) {
        let _ = state
            .gateway
            .ensure_accounts_in_default_channel("doubao", &[account.id.as_str().to_string()]);
    }
    Ok(account)
}

#[tauri::command]
pub async fn doubao_import_local(
    state: State<'_, AppState>,
    auto_channel: Option<bool>,
) -> Result<DoubaoImportReport> {
    let report = state.doubao.scan_local_sessions().await?;
    if auto_channel.unwrap_or(true) && !report.imported.is_empty() {
        let ids: Vec<String> = report
            .imported
            .iter()
            .map(|a| a.id.as_str().to_string())
            .collect();
        let _ = state
            .gateway
            .ensure_accounts_in_default_channel("doubao", &ids);
    }
    Ok(report)
}

#[tauri::command]
pub async fn doubao_qr_start(state: State<'_, AppState>) -> Result<DoubaoQrSession> {
    state.doubao.start_qr_login().await
}

#[tauri::command]
pub async fn doubao_qr_poll(
    state: State<'_, AppState>,
    session_id: String,
    note: Option<String>,
    auto_channel: Option<bool>,
) -> Result<DoubaoQrSession> {
    let out = state.doubao.poll_qr_login(&session_id, note).await?;
    if auto_channel.unwrap_or(true) {
        if let Some(ref acct) = out.account {
            let _ = state
                .gateway
                .ensure_accounts_in_default_channel("doubao", &[acct.id.as_str().to_string()]);
        }
    }
    Ok(out)
}

#[tauri::command]
pub async fn doubao_refresh_quota(state: State<'_, AppState>, id: String) -> Result<DoubaoAccount> {
    state.doubao.refresh_quota(&id).await
}

#[tauri::command]
pub async fn doubao_checkin(state: State<'_, AppState>, id: String) -> Result<DoubaoCheckinResult> {
    state.doubao.checkin(&id).await
}

#[tauri::command]
pub fn doubao_remove(state: State<'_, AppState>, id: String) -> Result<()> {
    let label = state
        .doubao
        .list()?
        .into_iter()
        .find(|a| a.id.as_str() == id)
        .map(|a| a.label);
    state.doubao.remove(&id)?;
    state
        .gateway
        .forget_account("doubao", &id, label.as_deref().unwrap_or(""));
    Ok(())
}

#[tauri::command]
pub fn doubao_set_enabled(
    state: State<'_, AppState>,
    id: String,
    enabled: bool,
) -> Result<DoubaoAccount> {
    state.doubao.set_enabled(&id, enabled)
}

#[tauri::command]
pub fn doubao_set_note(
    state: State<'_, AppState>,
    id: String,
    note: Option<String>,
) -> Result<DoubaoAccount> {
    state.doubao.set_note(&id, note)
}
