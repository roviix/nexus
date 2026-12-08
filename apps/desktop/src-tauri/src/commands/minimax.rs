//! MiniMax Code 账号 Tauri 命令。

use crate::state::AppState;
use nexus_core::{MinimaxAccountId, Result};
use nexus_minimax::{MinimaxAccount, MinimaxDeviceSession, MinimaxPollStatus, MinimaxRegion};
use nexus_store::activity;
use tauri::State;

#[tauri::command(async)]
pub fn minimax_list(state: State<'_, AppState>) -> Result<Vec<MinimaxAccount>> {
    state.minimax.list()
}

#[tauri::command(async)]
pub async fn minimax_device_start(
    state: State<'_, AppState>,
    region: Option<String>,
) -> Result<MinimaxDeviceSession> {
    let reg = region
        .as_deref()
        .map(MinimaxRegion::parse)
        .unwrap_or(MinimaxRegion::Cn);
    state.minimax.start_device_login(reg).await
}

#[tauri::command(async)]
pub async fn minimax_device_poll(
    state: State<'_, AppState>,
    session_id: String,
    note: Option<String>,
    auto_channel: Option<bool>,
) -> Result<MinimaxPollStatus> {
    let out = state
        .minimax
        .poll_device_login(&session_id, note.as_deref())
        .await?;
    if let MinimaxPollStatus::Authorized { ref account } = out {
        activity::info(
            &state.db,
            "minimax-code",
            Some(&account.label),
            "已通过网页授权添加 MiniMax 账号",
        );
        if auto_channel.unwrap_or(true) {
            let _ = state.gateway.ensure_accounts_in_default_channel(
                "minimax-code",
                &[account.id.as_str().to_string()],
            );
        }
    }
    Ok(out)
}

#[tauri::command(async)]
pub async fn minimax_import_text(
    state: State<'_, AppState>,
    text: String,
    region: Option<String>,
    note: Option<String>,
    auto_channel: Option<bool>,
) -> Result<MinimaxAccount> {
    let reg = region
        .as_deref()
        .map(MinimaxRegion::parse)
        .unwrap_or(MinimaxRegion::Cn);
    let acct = state
        .minimax
        .import_text(&text, reg, note.as_deref())
        .await?;
    activity::info(
        &state.db,
        "minimax-code",
        Some(&acct.label),
        "已导入 MiniMax 账号",
    );
    if auto_channel.unwrap_or(true) {
        let _ = state
            .gateway
            .ensure_accounts_in_default_channel("minimax-code", &[acct.id.as_str().to_string()]);
    }
    Ok(acct)
}

#[tauri::command(async)]
pub async fn minimax_refresh_quota(
    state: State<'_, AppState>,
    id: String,
) -> Result<MinimaxAccount> {
    state
        .minimax
        .refresh_quota(&MinimaxAccountId::from_raw(id))
        .await
}

#[tauri::command(async)]
pub fn minimax_remove(state: State<'_, AppState>, id: String) -> Result<()> {
    let mid = MinimaxAccountId::from_raw(id.clone());
    let label = state.minimax.get(&mid).ok().map(|a| a.label);
    state
        .gateway
        .forget_account("minimax-code", &id, label.as_deref().unwrap_or(""));
    state.minimax.remove(&mid)?;
    activity::info(
        &state.db,
        "minimax-code",
        label.as_deref(),
        "已删除 MiniMax 账号",
    );
    Ok(())
}

#[tauri::command(async)]
pub fn minimax_set_enabled(
    state: State<'_, AppState>,
    id: String,
    enabled: bool,
) -> Result<MinimaxAccount> {
    let mid = MinimaxAccountId::from_raw(id);
    let acct = state.minimax.set_enabled(&mid, enabled)?;
    if !enabled {
        state.gateway.platform_forget("minimax-code", &acct.label);
    }
    Ok(acct)
}

#[tauri::command(async)]
pub fn minimax_set_note(
    state: State<'_, AppState>,
    id: String,
    note: Option<String>,
) -> Result<MinimaxAccount> {
    state
        .minimax
        .set_note(&MinimaxAccountId::from_raw(id), note.as_deref())
}
