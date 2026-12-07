use remote_sessions_core::wifi::{
    AttemptId, ConnectionState, PhoneAttachment, PhoneCommandError, PhoneConnectRequest,
    PhoneConnection, PhoneInputReceipt, PhoneInventory, PhoneOutput, PhoneReattachment,
    PhoneStatus, PhoneTarget, PhoneTypedAction, PhoneViewScope,
};
use tauri::{Builder, Runtime, State, async_runtime::Mutex};

#[derive(Default)]
struct PhoneOwner(Mutex<Option<PhoneConnection>>);

#[tauri::command]
async fn wifi_phone_connect(
    request: PhoneConnectRequest,
    owner: State<'_, PhoneOwner>,
) -> Result<PhoneStatus, PhoneCommandError> {
    let mut active = owner.0.lock().await;
    let endpoint = request.private_endpoint()?;
    disconnect(&mut active).await;
    let phone = PhoneConnection::connect(endpoint);
    let status = phone.bridge_status();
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
async fn wifi_phone_status(owner: State<'_, PhoneOwner>) -> Result<PhoneStatus, PhoneCommandError> {
    let active = owner.0.lock().await;
    Ok(active.as_ref().map_or_else(
        || ConnectionState::Disconnected.into(),
        PhoneConnection::bridge_status,
    ))
}

#[tauri::command]
async fn wifi_phone_disconnect(
    owner: State<'_, PhoneOwner>,
) -> Result<PhoneStatus, PhoneCommandError> {
    let mut active = owner.0.lock().await;
    disconnect(&mut active).await;
    Ok(ConnectionState::Disconnected.into())
}

#[tauri::command]
async fn wifi_phone_repair(
    request: PhoneConnectRequest,
    owner: State<'_, PhoneOwner>,
) -> Result<PhoneStatus, PhoneCommandError> {
    let mut active = owner.0.lock().await;
    let endpoint = request.private_endpoint()?;
    disconnect(&mut active).await;
    let phone = PhoneConnection::repair(endpoint);
    let status = phone.bridge_status();
    *active = Some(phone);
    Ok(status)
}

#[tauri::command]
async fn wifi_phone_inventory(
    connection_id: AttemptId,
    cursor: Option<String>,
    owner: State<'_, PhoneOwner>,
) -> Result<PhoneInventory, PhoneCommandError> {
    scoped(&owner, &connection_id, |phone| phone.inventory(cursor)).await
}

#[tauri::command]
async fn wifi_phone_attach(
    connection_id: AttemptId,
    target: PhoneTarget,
    owner: State<'_, PhoneOwner>,
) -> Result<PhoneAttachment, PhoneCommandError> {
    scoped(&owner, &connection_id, |phone| phone.attach(target)).await
}

#[tauri::command]
async fn wifi_phone_read(
    connection_id: AttemptId,
    scope: PhoneViewScope,
    owner: State<'_, PhoneOwner>,
) -> Result<PhoneOutput, PhoneCommandError> {
    scoped(&owner, &connection_id, |phone| phone.read(scope)).await
}

#[tauri::command]
async fn wifi_phone_detach(
    connection_id: AttemptId,
    scope: PhoneViewScope,
    owner: State<'_, PhoneOwner>,
) -> Result<(), PhoneCommandError> {
    scoped(&owner, &connection_id, |phone| phone.detach(scope)).await
}

#[tauri::command]
async fn wifi_phone_request_control(
    connection_id: AttemptId,
    scope: PhoneViewScope,
    owner: State<'_, PhoneOwner>,
) -> Result<bool, PhoneCommandError> {
    scoped(&owner, &connection_id, |phone| phone.request_control(scope)).await
}

#[tauri::command]
async fn wifi_phone_release_control(
    connection_id: AttemptId,
    scope: PhoneViewScope,
    owner: State<'_, PhoneOwner>,
) -> Result<(), PhoneCommandError> {
    scoped(&owner, &connection_id, |phone| phone.release_control(scope)).await
}

#[tauri::command]
async fn wifi_phone_type(
    connection_id: AttemptId,
    scope: PhoneViewScope,
    action: PhoneTypedAction,
    owner: State<'_, PhoneOwner>,
) -> Result<PhoneInputReceipt, PhoneCommandError> {
    let response = {
        let active = owner.0.lock().await;
        let Some(phone) = active.as_ref().filter(|phone| phone.id() == &connection_id) else {
            return Ok(PhoneInputReceipt::Rejected);
        };
        phone.type_action(scope, action)
    };
    // The response belongs to the submitted action even if the owner now
    // holds a different connection. Core returns Unknown for a possible send.
    match response.await {
        Err(PhoneCommandError::Unavailable | PhoneCommandError::InvalidInput) => {
            Ok(PhoneInputReceipt::Rejected)
        }
        result => result,
    }
}

#[tauri::command]
async fn wifi_phone_reconnect(
    request: PhoneConnectRequest,
    target: PhoneTarget,
    owner: State<'_, PhoneOwner>,
) -> Result<PhoneReattachment, PhoneCommandError> {
    let endpoint = request.private_endpoint()?;
    let (connection_id, mut status) = {
        let mut active = owner.0.lock().await;
        disconnect(&mut active).await;
        let phone = PhoneConnection::reconnect(endpoint);
        let connection = (phone.id().clone(), phone.subscribe());
        *active = Some(phone);
        connection
    };
    let connected = *status
        .wait_for(|state| *state != ConnectionState::Connecting)
        .await
        .map_err(|_| PhoneCommandError::StaleAttempt)?
        == ConnectionState::Connected;
    if !connected {
        return Err(PhoneCommandError::Unavailable);
    }
    let attachment = scoped(&owner, &connection_id, |phone| phone.attach(target)).await?;
    Ok(PhoneReattachment {
        connection_id,
        attachment,
    })
}

async fn scoped<T, F>(
    owner: &PhoneOwner,
    connection_id: &AttemptId,
    request: impl FnOnce(&PhoneConnection) -> F,
) -> Result<T, PhoneCommandError>
where
    F: Future<Output = Result<T, PhoneCommandError>>,
{
    let response = {
        let active = owner.0.lock().await;
        let phone = active
            .as_ref()
            .filter(|phone| phone.id() == connection_id)
            .ok_or(PhoneCommandError::StaleAttempt)?;
        request(phone)
    };
    let result = response.await;
    let active = owner.0.lock().await;
    if active.as_ref().is_some_and(|phone| {
        phone.id() == connection_id && phone.status() == ConnectionState::Connected
    }) {
        result
    } else {
        Err(PhoneCommandError::StaleAttempt)
    }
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
            wifi_phone_inventory,
            wifi_phone_attach,
            wifi_phone_read,
            wifi_phone_detach,
            wifi_phone_request_control,
            wifi_phone_release_control,
            wifi_phone_type,
            wifi_phone_reconnect,
        ])
}
