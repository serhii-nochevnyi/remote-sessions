use remote_sessions_core::wifi::{
    AttemptId, ConnectionState, PhoneAttachment, PhoneCommandError, PhoneConnectRequest,
    PhoneConnection, PhoneInputReceipt, PhoneInventory, PhoneOutput, PhoneReattachment,
    PhoneStatus, PhoneTarget, PhoneTypedAction, PhoneViewScope, PrivateEndpoint,
};
use tauri::{Builder, Runtime, State, async_runtime::Mutex};

#[derive(Default)]
struct PhoneOwner(Mutex<PhoneConnections>);

#[derive(Default)]
struct PhoneConnections {
    reserved: Option<AttemptId>,
    active: Option<PhoneConnection>,
}

impl PhoneConnections {
    async fn start(
        &mut self,
        connection_id: AttemptId,
        endpoint: PrivateEndpoint,
        connect: fn(PrivateEndpoint, AttemptId) -> PhoneConnection,
    ) -> Result<&PhoneConnection, PhoneCommandError> {
        if self.reserved.as_ref() != Some(&connection_id) {
            return Err(PhoneCommandError::StaleAttempt);
        }
        self.reserved = None;
        if let Some(mut previous) = self.active.take() {
            previous.disconnect().await;
        }
        Ok(self.active.insert(connect(endpoint, connection_id)))
    }

    fn get(&self, connection_id: &AttemptId) -> Option<&PhoneConnection> {
        self.active
            .as_ref()
            .filter(|phone| phone.id() == connection_id)
    }
}

#[tauri::command]
async fn wifi_phone_reserve(owner: State<'_, PhoneOwner>) -> Result<AttemptId, PhoneCommandError> {
    let mut connections = owner.0.lock().await;
    let connection_id = AttemptId::reserve();
    connections.reserved = Some(connection_id.clone());
    Ok(connection_id)
}

#[tauri::command]
async fn wifi_phone_connect(
    connection_id: AttemptId,
    request: PhoneConnectRequest,
    owner: State<'_, PhoneOwner>,
) -> Result<PhoneStatus, PhoneCommandError> {
    let endpoint = request.private_endpoint()?;
    let mut connections = owner.0.lock().await;
    let phone = connections
        .start(connection_id, endpoint, PhoneConnection::connect)
        .await?;
    Ok(phone.bridge_status())
}

#[tauri::command]
async fn wifi_phone_confirm_fingerprint(
    attempt_id: AttemptId,
    owner: State<'_, PhoneOwner>,
) -> Result<ConnectionState, PhoneCommandError> {
    let response = {
        let connections = owner.0.lock().await;
        let phone = connections
            .get(&attempt_id)
            .ok_or(PhoneCommandError::StaleAttempt)?;
        phone.confirm_fingerprint(attempt_id)
    };
    response.await
}

#[tauri::command]
async fn wifi_phone_status(
    connection_id: Option<AttemptId>,
    owner: State<'_, PhoneOwner>,
) -> Result<PhoneStatus, PhoneCommandError> {
    let Some(connection_id) = connection_id else {
        // The platform probe must never adopt or pulse another renderer's connection.
        return Ok(ConnectionState::Disconnected.into());
    };
    let connections = owner.0.lock().await;
    if let Some(phone) = connections.get(&connection_id) {
        if !phone.renderer_pulse(&connection_id) && phone.status() == ConnectionState::Connected {
            return Ok(ConnectionState::Reconnect.into());
        }
        return Ok(phone.bridge_status());
    }
    if connections.reserved.as_ref() == Some(&connection_id) {
        return Ok(ConnectionState::Connecting.into());
    }
    Err(PhoneCommandError::StaleAttempt)
}

#[tauri::command]
async fn wifi_phone_disconnect(
    connection_id: AttemptId,
    owner: State<'_, PhoneOwner>,
) -> Result<PhoneStatus, PhoneCommandError> {
    let mut connections = owner.0.lock().await;
    if connections.reserved.as_ref() == Some(&connection_id) {
        connections.reserved = None;
    }
    if let Some(mut phone) = connections
        .active
        .take_if(|phone| phone.id() == &connection_id)
    {
        phone.disconnect().await;
    }
    Ok(ConnectionState::Disconnected.into())
}

#[tauri::command]
async fn wifi_phone_repair(
    connection_id: AttemptId,
    request: PhoneConnectRequest,
    owner: State<'_, PhoneOwner>,
) -> Result<PhoneStatus, PhoneCommandError> {
    let endpoint = request.private_endpoint()?;
    let mut connections = owner.0.lock().await;
    let phone = connections
        .start(connection_id, endpoint, PhoneConnection::repair)
        .await?;
    Ok(phone.bridge_status())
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
        let connections = owner.0.lock().await;
        let Some(phone) = connections.get(&connection_id) else {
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
    connection_id: AttemptId,
    request: PhoneConnectRequest,
    target: PhoneTarget,
    owner: State<'_, PhoneOwner>,
) -> Result<PhoneReattachment, PhoneCommandError> {
    let endpoint = request.private_endpoint()?;
    let mut status = {
        let mut connections = owner.0.lock().await;
        connections
            .start(connection_id.clone(), endpoint, PhoneConnection::reconnect)
            .await?
            .subscribe()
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
        let connections = owner.0.lock().await;
        let phone = connections
            .get(connection_id)
            .ok_or(PhoneCommandError::StaleAttempt)?;
        request(phone)
    };
    let result = response.await;
    let connections = owner.0.lock().await;
    if connections
        .get(connection_id)
        .is_some_and(|phone| phone.status() == ConnectionState::Connected)
    {
        result
    } else {
        Err(PhoneCommandError::StaleAttempt)
    }
}

pub(super) fn register_ios_handler<R: Runtime>(builder: Builder<R>) -> Builder<R> {
    builder
        .manage(PhoneOwner::default())
        .invoke_handler(tauri::generate_handler![
            super::scaffold_status,
            wifi_phone_reserve,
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
