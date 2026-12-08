//! 美团妙手 CatPaw 账号 Tauri 命令。

use crate::state::AppState;
use nexus_catpaw::{
    CatpawAccount, CatpawImportReport, CatpawLoginPollStatus, CatpawLoginSession, CatpawProbe,
};
use nexus_core::{CatpawAccountId, Result};
use nexus_store::activity;
use tauri::State;

#[tauri::command(async)]
pub fn catpaw_list(state: State<'_, AppState>) -> Result<Vec<CatpawAccount>> {
    state.catpaw.list()
}

#[tauri::command(async)]
pub fn catpaw_probe_local(state: State<'_, AppState>) -> Result<CatpawProbe> {
    Ok(state.catpaw.probe_local())
}

#[tauri::command(async)]
pub async fn catpaw_login_start(state: State<'_, AppState>) -> Result<CatpawLoginSession> {
    state.catpaw.start_login().await
}

#[tauri::command(async)]
pub async fn catpaw_login_poll(
    state: State<'_, AppState>,
    session_id: String,
    note: Option<String>,
    auto_channel: Option<bool>,
) -> Result<CatpawLoginPollStatus> {
    let out = state
        .catpaw
        .poll_login(&session_id, note.as_deref())
        .await?;
    if let CatpawLoginPollStatus::Authorized { ref account } = out {
        activity::info(
            &state.db,
            "catpaw",
            Some(&account.label),
            "已通过网页登录添加美团妙手账号",
        );
        if auto_channel.unwrap_or(true) {
            let _ = state
                .gateway
                .ensure_accounts_in_default_channel("catpaw", &[account.id.as_str().to_string()]);
        }
    }
    Ok(out)
}

#[tauri::command(async)]
pub async fn catpaw_import_local(
    state: State<'_, AppState>,
    note: Option<String>,
    auto_channel: Option<bool>,
) -> Result<CatpawImportReport> {
    let report = state.catpaw.import_local(note.as_deref()).await?;
    for a in &report.accounts {
        activity::info(
            &state.db,
            "catpaw",
            Some(&a.label),
            "从本机妙手桌面端导入了账号",
        );
    }
    if auto_channel.unwrap_or(true) && !report.accounts.is_empty() {
        let ids: Vec<String> = report
            .accounts
            .iter()
            .map(|a| a.id.as_str().to_string())
            .collect();
        let _ = state
            .gateway
            .ensure_accounts_in_default_channel("catpaw", &ids);
    }
    Ok(report)
}

#[tauri::command(async)]
pub async fn catpaw_import_text(
    state: State<'_, AppState>,
    text: String,
    note: Option<String>,
    auto_channel: Option<bool>,
) -> Result<CatpawImportReport> {
    let report = state.catpaw.import_text(&text, note.as_deref()).await?;
    for a in &report.accounts {
        activity::info(&state.db, "catpaw", Some(&a.label), "已导入美团妙手账号");
    }
    if auto_channel.unwrap_or(true) && !report.accounts.is_empty() {
        let ids: Vec<String> = report
            .accounts
            .iter()
            .map(|a| a.id.as_str().to_string())
            .collect();
        let _ = state
            .gateway
            .ensure_accounts_in_default_channel("catpaw", &ids);
    }
    Ok(report)
}

#[tauri::command(async)]
pub async fn catpaw_refresh_quota(state: State<'_, AppState>, id: String) -> Result<CatpawAccount> {
    state
        .catpaw
        .refresh_quota(&CatpawAccountId::from_raw(id))
        .await
}

#[tauri::command(async)]
pub fn catpaw_remove(state: State<'_, AppState>, id: String) -> Result<()> {
    let cid = CatpawAccountId::from_raw(id.clone());
    let label = state.catpaw.get(&cid).ok().map(|a| a.label);
    state
        .gateway
        .forget_account("catpaw", &id, label.as_deref().unwrap_or(""));
    state.catpaw.remove(&cid)?;
    activity::info(&state.db, "catpaw", label.as_deref(), "已删除美团妙手账号");
    Ok(())
}

#[tauri::command(async)]
pub fn catpaw_set_enabled(
    state: State<'_, AppState>,
    id: String,
    enabled: bool,
) -> Result<CatpawAccount> {
    let cid = CatpawAccountId::from_raw(id);
    let acct = state.catpaw.set_enabled(&cid, enabled)?;
    if !enabled {
        state.gateway.platform_forget("catpaw", &acct.label);
    }
    Ok(acct)
}

#[tauri::command(async)]
pub fn catpaw_set_note(
    state: State<'_, AppState>,
    id: String,
    note: Option<String>,
) -> Result<CatpawAccount> {
    state
        .catpaw
        .set_note(&CatpawAccountId::from_raw(id), note.as_deref())
}
