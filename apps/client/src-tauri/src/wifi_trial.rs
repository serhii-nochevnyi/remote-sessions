use remote_sessions_core::wifi::{
    AttemptId, ConnectionState, PhoneCommandError, PhoneConnectRequest, PhoneConnection,
};
use tauri::{Builder, Runtime, State, async_runtime::Mutex};

#[derive(Default)]
struct PhoneOwner(Mutex<Option<PhoneConnection>>);

#[tauri::command]
async fn wifi_phone_connect(
    request: PhoneConnectRequest,
    owner: State<'_, PhoneOwner>,
) -> Result<ConnectionState, PhoneCommandError> {
    let mut active = owner.0.lock().await;
    let endpoint = request.private_endpoint()?;
    disconnect(&mut active).await;
    let phone = PhoneConnection::connect(endpoint);
    let status = phone.status();
    *active = Some(phone);
    Ok(status)
}

#[tauri::command]
async fn wifi_phone_confirm_fingerprint(
    attempt_id: AttemptId,
    owner: State<'_, PhoneOwner>,
) -> Result<ConnectionState, PhoneCommandError> {
    let response = {
        let active = owner.0.lock().await;
        let phone = active.as_ref().ok_or(PhoneCommandError::StaleAttempt)?;
        phone.confirm_fingerprint(attempt_id)
    };
    response.await
}

#[tauri::command]
async fn wifi_phone_status(
    owner: State<'_, PhoneOwner>,
) -> Result<ConnectionState, PhoneCommandError> {
    let active = owner.0.lock().await;
    Ok(active
        .as_ref()
        .map_or(ConnectionState::Disconnected, PhoneConnection::status))
}

#[tauri::command]
async fn wifi_phone_disconnect(
    owner: State<'_, PhoneOwner>,
) -> Result<ConnectionState, PhoneCommandError> {
    let mut active = owner.0.lock().await;
    disconnect(&mut active).await;
    Ok(ConnectionState::Disconnected)
}

#[tauri::command]
async fn wifi_phone_repair(
    request: PhoneConnectRequest,
    owner: State<'_, PhoneOwner>,
) -> Result<ConnectionState, PhoneCommandError> {
    let mut active = owner.0.lock().await;
    let endpoint = request.private_endpoint()?;
    disconnect(&mut active).await;
    let phone = PhoneConnection::repair(endpoint);
    let status = phone.status();
    *active = Some(phone);
    Ok(status)
}

async fn disconnect(active: &mut Option<PhoneConnection>) {
    if let Some(mut phone) = active.take() {
        phone.disconnect().await;
    }
}

pub(super) fn register_ios_handler<R: Runtime>(builder: Builder<R>) -> Builder<R> {
    builder
        .manage(PhoneOwner::default())
        .invoke_handler(tauri::generate_handler![
            super::scaffold_status,
            wifi_phone_connect,
            wifi_phone_confirm_fingerprint,
            wifi_phone_status,
            wifi_phone_disconnect,
            wifi_phone_repair,
        ])
}
