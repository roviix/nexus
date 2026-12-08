//! 阶跃星辰 StepCode 账号 Tauri 命令。

use crate::state::AppState;
use nexus_core::{Result, StepcodeAccountId};
use nexus_stepcode::{
    StepcodeAccount, StepcodeBackend, StepcodeImportReport, StepcodeLoginPollStatus,
    StepcodeLoginSession, StepcodeProbe,
};
use nexus_store::activity;
use tauri::State;

#[tauri::command(async)]
pub fn stepcode_list(state: State<'_, AppState>) -> Result<Vec<StepcodeAccount>> {
    state.stepcode.list()
}

#[tauri::command(async)]
pub fn stepcode_probe_local(state: State<'_, AppState>) -> Result<StepcodeProbe> {
    Ok(state.stepcode.probe_local())
}

#[tauri::command(async)]
pub async fn stepcode_login_start(
    state: State<'_, AppState>,
    backend: Option<String>,
) -> Result<StepcodeLoginSession> {
    let b = backend
        .as_deref()
        .map(StepcodeBackend::parse)
        .unwrap_or(StepcodeBackend::StepPlan);
    state.stepcode.start_login(b).await
}

#[tauri::command(async)]
pub async fn stepcode_login_poll(
    state: State<'_, AppState>,
    session_id: String,
    note: Option<String>,
    auto_channel: Option<bool>,
) -> Result<StepcodeLoginPollStatus> {
    let out = state
        .stepcode
        .poll_login(&session_id, note.as_deref())
        .await?;
    if let StepcodeLoginPollStatus::Authorized { ref account } = out {
        activity::info(
            &state.db,
            "stepcode",
            Some(&account.label),
            "已通过网页登录添加 StepCode 账号",
        );
        if auto_channel.unwrap_or(true) {
            let _ = state
                .gateway
                .ensure_accounts_in_default_channel("stepcode", &[account.id.as_str().to_string()]);
        }
    }
    Ok(out)
}

#[tauri::command(async)]
pub async fn stepcode_import_local(
    state: State<'_, AppState>,
    note: Option<String>,
    auto_channel: Option<bool>,
) -> Result<StepcodeImportReport> {
    let report = state.stepcode.import_local(note.as_deref()).await?;
    for a in &report.accounts {
        activity::info(
            &state.db,
            "stepcode",
            Some(&a.label),
            "从本机客户端导入了 StepCode 账号",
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
            .ensure_accounts_in_default_channel("stepcode", &ids);
    }
    Ok(report)
}

#[tauri::command(async)]
pub async fn stepcode_import_text(
    state: State<'_, AppState>,
    text: String,
    backend: Option<String>,
    note: Option<String>,
    auto_channel: Option<bool>,
) -> Result<StepcodeImportReport> {
    let b = backend.as_deref().map(StepcodeBackend::parse);
    let report = state
        .stepcode
        .import_text(&text, b, note.as_deref())
        .await?;
    for a in &report.accounts {
        activity::info(
            &state.db,
            "stepcode",
            Some(&a.label),
            "已导入 StepCode 账号",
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
            .ensure_accounts_in_default_channel("stepcode", &ids);
    }
    Ok(report)
}

#[tauri::command(async)]
pub async fn stepcode_refresh_quota(
    state: State<'_, AppState>,
    id: String,
) -> Result<StepcodeAccount> {
    state
        .stepcode
        .refresh_quota(&StepcodeAccountId::from_raw(id))
        .await
}

#[tauri::command(async)]
pub fn stepcode_remove(state: State<'_, AppState>, id: String) -> Result<()> {
    let sid = StepcodeAccountId::from_raw(id.clone());
    let label = state.stepcode.get(&sid).ok().map(|a| a.label);
    state
        .gateway
        .forget_account("stepcode", &id, label.as_deref().unwrap_or(""));
    state.stepcode.remove(&sid)?;
    activity::info(
        &state.db,
        "stepcode",
        label.as_deref(),
        "已删除 StepCode 账号",
    );
    Ok(())
}

#[tauri::command(async)]
pub fn stepcode_set_enabled(
    state: State<'_, AppState>,
    id: String,
    enabled: bool,
) -> Result<StepcodeAccount> {
    let sid = StepcodeAccountId::from_raw(id);
    let acct = state.stepcode.set_enabled(&sid, enabled)?;
    if !enabled {
        state.gateway.platform_forget("stepcode", &acct.label);
    }
    Ok(acct)
}

#[tauri::command(async)]
pub fn stepcode_set_note(
    state: State<'_, AppState>,
    id: String,
    note: Option<String>,
) -> Result<StepcodeAccount> {
    state
        .stepcode
        .set_note(&StepcodeAccountId::from_raw(id), note.as_deref())
}
