//! Tabbit 浏览器账号 Tauri 命令：扫描本机浏览器导入、粘贴 Cookie/Token 导入、周期用量刷新与签到。

use crate::state::AppState;
use nexus_core::Result;
use nexus_tabbit::{TabbitAccount, TabbitImportReport};
use tauri::State;

#[tauri::command]
pub fn tabbit_list(state: State<'_, AppState>) -> Result<Vec<TabbitAccount>> {
    state.tabbit.list()
}

#[tauri::command]
pub async fn tabbit_import_local(
    state: State<'_, AppState>,
    auto_channel: Option<bool>,
) -> Result<TabbitImportReport> {
    let report = state.tabbit.scan_local_sessions().await?;
    if auto_channel.unwrap_or(true) && !report.imported.is_empty() {
        let ids: Vec<String> = report
            .imported
            .iter()
            .map(|a| a.id.as_str().to_string())
            .collect();
        let _ = state
            .gateway
            .ensure_accounts_in_default_channel("tabbit", &ids);
    }
    Ok(report)
}

#[tauri::command]
pub async fn tabbit_import(
    state: State<'_, AppState>,
    text: String,
    site: Option<String>,
    display_name: Option<String>,
    note: Option<String>,
    auto_channel: Option<bool>,
) -> Result<TabbitAccount> {
    let acct = state
        .tabbit
        .import_cookie_or_json(&text, site.as_deref(), display_name, note)
        .await?;
    if auto_channel.unwrap_or(true) {
        let _ = state
            .gateway
            .ensure_accounts_in_default_channel("tabbit", &[acct.id.as_str().to_string()]);
    }
    Ok(acct)
}

#[tauri::command]
pub async fn tabbit_refresh_quota(state: State<'_, AppState>, id: String) -> Result<TabbitAccount> {
    state.tabbit.refresh_quota(&id).await
}

#[tauri::command]
pub async fn tabbit_checkin(state: State<'_, AppState>, id: String) -> Result<TabbitAccount> {
    state.tabbit.checkin(&id).await
}

#[tauri::command]
pub fn tabbit_remove(state: State<'_, AppState>, id: String) -> Result<()> {
    let label = state.tabbit.get(&id).ok().map(|a| a.label);
    state.tabbit.remove(&id)?;
    state
        .gateway
        .forget_account("tabbit", &id, label.as_deref().unwrap_or(""));
    Ok(())
}

#[tauri::command]
pub fn tabbit_set_enabled(
    state: State<'_, AppState>,
    id: String,
    enabled: bool,
) -> Result<TabbitAccount> {
    state.tabbit.set_enabled(&id, enabled)
}

#[tauri::command]
pub fn tabbit_set_note(
    state: State<'_, AppState>,
    id: String,
    note: Option<String>,
) -> Result<TabbitAccount> {
    state.tabbit.update_note(&id, note)
}
