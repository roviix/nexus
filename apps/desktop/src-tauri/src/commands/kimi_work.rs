//! Kimi Work 账号 Tauri 命令。

use crate::state::AppState;
use nexus_core::{KimiWorkAccountId, Result};
use nexus_kimi_work::{KimiWorkAccount, KimiWorkImportReport, KimiWorkProbe};
use nexus_store::activity;
use tauri::State;

#[tauri::command(async)]
pub fn kimi_work_list(state: State<'_, AppState>) -> Result<Vec<KimiWorkAccount>> {
    state.kimi_work.list()
}

#[tauri::command(async)]
pub fn kimi_work_probe_local(state: State<'_, AppState>) -> Result<KimiWorkProbe> {
    Ok(state.kimi_work.probe_local())
}

#[tauri::command(async)]
pub async fn kimi_work_import_local(
    state: State<'_, AppState>,
    note: Option<String>,
    auto_channel: Option<bool>,
) -> Result<KimiWorkImportReport> {
    let report = state.kimi_work.import_local(note.as_deref()).await?;
    for a in &report.accounts {
        activity::info(
            &state.db,
            "kimi-work",
            Some(&a.label),
            "从本机 Kimi 桌面端导入了 Work 账号",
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
            .ensure_accounts_in_default_channel("kimi-work", &ids);
    }
    Ok(report)
}

#[tauri::command(async)]
pub async fn kimi_work_import_text(
    state: State<'_, AppState>,
    text: String,
    note: Option<String>,
    auto_channel: Option<bool>,
) -> Result<KimiWorkImportReport> {
    let report = state.kimi_work.import_text(&text, note.as_deref()).await?;
    for a in &report.accounts {
        activity::info(
            &state.db,
            "kimi-work",
            Some(&a.label),
            "已导入 Kimi Work 账号",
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
            .ensure_accounts_in_default_channel("kimi-work", &ids);
    }
    Ok(report)
}

#[tauri::command(async)]
pub async fn kimi_work_refresh_quota(
    state: State<'_, AppState>,
    id: String,
) -> Result<KimiWorkAccount> {
    state
        .kimi_work
        .refresh_quota(&KimiWorkAccountId::from_raw(id))
        .await
}

#[tauri::command(async)]
pub fn kimi_work_remove(state: State<'_, AppState>, id: String) -> Result<()> {
    let kid = KimiWorkAccountId::from_raw(id.clone());
    let label = state.kimi_work.get(&kid).ok().map(|a| a.label);
    state
        .gateway
        .forget_account("kimi-work", &id, label.as_deref().unwrap_or(""));
    state.kimi_work.remove(&kid)?;
    activity::info(
        &state.db,
        "kimi-work",
        label.as_deref(),
        "已删除 Kimi Work 账号",
    );
    Ok(())
}

#[tauri::command(async)]
pub fn kimi_work_set_enabled(
    state: State<'_, AppState>,
    id: String,
    enabled: bool,
) -> Result<KimiWorkAccount> {
    let kid = KimiWorkAccountId::from_raw(id);
    let acct = state.kimi_work.set_enabled(&kid, enabled)?;
    if !enabled {
        state.gateway.platform_forget("kimi-work", &acct.label);
    }
    Ok(acct)
}

#[tauri::command(async)]
pub fn kimi_work_set_note(
    state: State<'_, AppState>,
    id: String,
    note: Option<String>,
) -> Result<KimiWorkAccount> {
    state
        .kimi_work
        .set_note(&KimiWorkAccountId::from_raw(id), note.as_deref())
}
