use remote_sessions_core::wifi::{
    AttemptId, ConnectionState, PhoneAttachment, PhoneCommandError, PhoneConnectRequest,
    PhoneConnection, PhoneInputReceipt, PhoneInventory, PhoneOutput, PhoneReattachment,
    PhoneStatus, PhoneTarget, PhoneTypedAction, PhoneViewScope, PrivateEndpoint,
};
use std::sync::{Mutex, MutexGuard};
use tauri::{
    Builder, Manager, Runtime, State, WindowEvent, async_runtime::Mutex as AsyncMutex,
    webview::PageLoadEvent,
};

const PHONE_WEBVIEW: &str = "main";

#[derive(Default)]
struct PhoneOwner {
    connections: Mutex<PhoneConnections>,
    starts: AsyncMutex<()>,
}

impl PhoneOwner {
    fn lock(&self) -> MutexGuard<'_, PhoneConnections> {
        self.connections.lock().unwrap()
    }

    async fn start<T>(
        &self,
        renderer_epoch: u32,
        connection_id: AttemptId,
        endpoint: PrivateEndpoint,
        connect: fn(PrivateEndpoint, AttemptId) -> PhoneConnection,
        read: impl FnOnce(&PhoneConnection) -> T,
    ) -> Result<T, PhoneCommandError> {
        let _start = self.starts.lock().await;
        let retired = {
            let mut connections = self.lock();
            connections.check_reservation(renderer_epoch, &connection_id)?;
            connections.retire_active();
            connections.retired.take()
        };
        if let Some(mut phone) = retired {
            phone.disconnect().await;
        }

        let mut connections = self.lock();
        // @invariant: Native lifecycle loss can invalidate the reservation during teardown.
        connections.take_reservation(renderer_epoch, &connection_id)?;
        let (_, phone) = connections
            .active
            .insert((renderer_epoch, connect(endpoint, connection_id)));
        Ok(read(phone))
    }
}

#[derive(Default)]
struct PhoneConnections {
    page_live: bool,
    issued_epoch: u32,
    admission_epoch: u32,
    reserved: Option<(u32, AttemptId)>,
    active: Option<(u32, PhoneConnection)>,
    retired: Option<PhoneConnection>,
}

impl PhoneConnections {
    fn page_started(&mut self) {
        self.renderer_lost();
        self.page_live = true;
    }

    fn renderer_lost(&mut self) {
        self.page_live = false;
        self.admission_epoch = self.issued_epoch;
        self.reserved = None;
        self.retire_active();
    }

    fn begin_renderer(&mut self) -> Result<u32, PhoneCommandError> {
        if !self.page_live {
            return Err(PhoneCommandError::StaleAttempt);
        }
        self.issued_epoch = self
            .issued_epoch
            .checked_add(1)
            .ok_or(PhoneCommandError::Unavailable)?;
        Ok(self.issued_epoch)
    }

    fn reserve(&mut self, renderer_epoch: u32) -> Result<AttemptId, PhoneCommandError> {
        if renderer_epoch <= self.admission_epoch || renderer_epoch > self.issued_epoch {
            return Err(PhoneCommandError::StaleAttempt);
        }
        self.admission_epoch = renderer_epoch;
        let connection_id = AttemptId::reserve();
        self.reserved = Some((renderer_epoch, connection_id.clone()));
        Ok(connection_id)
    }

    fn check_reservation(
        &self,
        renderer_epoch: u32,
        connection_id: &AttemptId,
    ) -> Result<(), PhoneCommandError> {
        self.reserved
            .as_ref()
            .filter(|(epoch, id)| *epoch == renderer_epoch && id == connection_id)
            .map(|_| ())
            .ok_or(PhoneCommandError::StaleAttempt)
    }

    fn take_reservation(
        &mut self,
        renderer_epoch: u32,
        connection_id: &AttemptId,
    ) -> Result<(), PhoneCommandError> {
        self.check_reservation(renderer_epoch, connection_id)?;
        self.reserved = None;
        Ok(())
    }

    fn get(&self, connection_id: &AttemptId) -> Option<&PhoneConnection> {
        self.active
            .as_ref()
            .map(|(_, phone)| phone)
            .filter(|phone| phone.id() == connection_id)
    }

    fn retire_active(&mut self) {
        if let Some((_, phone)) = self.active.take() {
            phone.retire_renderer();
            self.retired = Some(phone);
        }
    }

    fn retire(&mut self, renderer_epoch: u32) {
        if renderer_epoch == 0 || renderer_epoch > self.issued_epoch {
            return;
        }
        self.admission_epoch = self.admission_epoch.max(renderer_epoch);
        self.reserved.take_if(|(epoch, _)| *epoch <= renderer_epoch);
        if self
            .active
            .as_ref()
            .is_some_and(|(epoch, _)| *epoch == renderer_epoch)
        {
            self.retire_active();
        }
    }
}

#[tauri::command]
fn wifi_phone_begin_renderer(owner: State<'_, PhoneOwner>) -> Result<u32, PhoneCommandError> {
    owner.lock().begin_renderer()
}

#[tauri::command]
fn wifi_phone_reserve(
    renderer_epoch: u32,
    owner: State<'_, PhoneOwner>,
) -> Result<AttemptId, PhoneCommandError> {
    owner.lock().reserve(renderer_epoch)
}

#[tauri::command]
async fn wifi_phone_connect(
    renderer_epoch: u32,
    connection_id: AttemptId,
    request: PhoneConnectRequest,
    owner: State<'_, PhoneOwner>,
) -> Result<PhoneStatus, PhoneCommandError> {
    let endpoint = request.private_endpoint()?;
    owner
        .start(
            renderer_epoch,
            connection_id,
            endpoint,
            PhoneConnection::connect,
            PhoneConnection::bridge_status,
        )
        .await
}

#[tauri::command]
async fn wifi_phone_confirm_fingerprint(
    attempt_id: AttemptId,
    owner: State<'_, PhoneOwner>,
) -> Result<ConnectionState, PhoneCommandError> {
    let response = {
        let connections = owner.lock();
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
        return Ok(ConnectionState::Disconnected.into());
    };
    let mut connections = owner.lock();
    if let Some(phone) = connections.get(&connection_id) {
        let pulsed = phone.renderer_pulse(&connection_id);
        let status = phone.bridge_status();
        if !pulsed {
            connections.retire_active();
        }
        return Ok(status);
    }
    if connections
        .reserved
        .as_ref()
        .is_some_and(|(_, id)| id == &connection_id)
    {
        return Ok(ConnectionState::Connecting.into());
    }
    Err(PhoneCommandError::StaleAttempt)
}

#[tauri::command]
fn wifi_phone_disconnect(
    renderer_epoch: u32,
    owner: State<'_, PhoneOwner>,
) -> Result<PhoneStatus, PhoneCommandError> {
    owner.lock().retire(renderer_epoch);
    Ok(ConnectionState::Disconnected.into())
}

#[tauri::command]
async fn wifi_phone_repair(
    renderer_epoch: u32,
    connection_id: AttemptId,
    request: PhoneConnectRequest,
    owner: State<'_, PhoneOwner>,
) -> Result<PhoneStatus, PhoneCommandError> {
    let endpoint = request.private_endpoint()?;
    owner
        .start(
            renderer_epoch,
            connection_id,
            endpoint,
            PhoneConnection::repair,
            PhoneConnection::bridge_status,
        )
        .await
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
        let connections = owner.lock();
        let Some(phone) = connections.get(&connection_id) else {
            return Ok(PhoneInputReceipt::Rejected);
        };
        phone.type_action(scope, action)
    };
    match response.await {
        Err(PhoneCommandError::Unavailable | PhoneCommandError::InvalidInput) => {
            Ok(PhoneInputReceipt::Rejected)
        }
        result => result,
    }
}

#[tauri::command]
async fn wifi_phone_reconnect(
    renderer_epoch: u32,
    connection_id: AttemptId,
    request: PhoneConnectRequest,
    target: PhoneTarget,
    owner: State<'_, PhoneOwner>,
) -> Result<PhoneReattachment, PhoneCommandError> {
    let endpoint = request.private_endpoint()?;
    let mut status = owner
        .start(
            renderer_epoch,
            connection_id.clone(),
            endpoint,
            PhoneConnection::reconnect,
            PhoneConnection::subscribe,
        )
        .await?;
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
        let connections = owner.lock();
        let phone = connections
            .get(connection_id)
            .ok_or(PhoneCommandError::StaleAttempt)?;
        request(phone)
    };
    let result = response.await;
    let connections = owner.lock();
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
        .on_page_load(|webview, payload| {
            if webview.label() == PHONE_WEBVIEW && payload.event() == PageLoadEvent::Started {
                webview.state::<PhoneOwner>().lock().page_started();
            }
        })
        .on_web_content_process_terminate(|webview| {
            if webview.label() == PHONE_WEBVIEW {
                webview.state::<PhoneOwner>().lock().renderer_lost();
                let _ = webview.reload();
            }
        })
        .on_window_event(|window, event| {
            if window.label() == PHONE_WEBVIEW && matches!(event, WindowEvent::Destroyed) {
                window.state::<PhoneOwner>().lock().renderer_lost();
            }
        })
        .invoke_handler(tauri::generate_handler![
            super::scaffold_status,
            wifi_phone_begin_renderer,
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn native_renderer_loss_clears_admission_until_a_new_page_starts() {
        let mut connections = PhoneConnections::default();
        assert_eq!(
            connections.begin_renderer(),
            Err(PhoneCommandError::StaleAttempt)
        );
        connections.page_started();
        let retired = connections.begin_renderer().unwrap();
        let retired_id = connections.reserve(retired).unwrap();
        let unreserved = connections.begin_renderer().unwrap();

        connections.renderer_lost();
        assert_eq!(
            connections.begin_renderer(),
            Err(PhoneCommandError::StaleAttempt)
        );
        assert_eq!(
            connections.take_reservation(retired, &retired_id),
            Err(PhoneCommandError::StaleAttempt)
        );

        connections.page_started();
        assert_eq!(
            connections.reserve(unreserved),
            Err(PhoneCommandError::StaleAttempt)
        );
        let successor = connections.begin_renderer().unwrap();
        let id = connections.reserve(successor).unwrap();
        connections.retire(retired);
        assert_eq!(connections.take_reservation(successor, &id), Ok(()));
    }

    #[test]
    fn renderer_retirement_before_reserve_closes_admission() {
        let mut connections = PhoneConnections::default();
        connections.page_started();
        let retired = connections.begin_renderer().unwrap();
        connections.retire(retired);
        assert_eq!(
            connections.reserve(retired),
            Err(PhoneCommandError::StaleAttempt)
        );
        assert!(connections.reserved.is_none());
    }

    #[test]
    fn delayed_renderer_commands_leave_successor_reservation_in_place() {
        let mut connections = PhoneConnections::default();
        connections.page_started();
        let retired = connections.begin_renderer().unwrap();
        let retired_id = connections.reserve(retired).unwrap();
        let successor = connections.begin_renderer().unwrap();
        let id = connections.reserve(successor).unwrap();

        assert_eq!(
            connections.reserve(retired),
            Err(PhoneCommandError::StaleAttempt)
        );
        assert_eq!(
            connections.take_reservation(retired, &retired_id),
            Err(PhoneCommandError::StaleAttempt)
        );
        assert_eq!(
            connections.take_reservation(successor, &retired_id),
            Err(PhoneCommandError::StaleAttempt)
        );
        connections.retire(retired);

        assert_eq!(connections.take_reservation(successor, &id), Ok(()));
        assert_eq!(
            connections.reserve(successor),
            Err(PhoneCommandError::StaleAttempt)
        );
    }

    #[test]
    fn newer_renderer_retirement_fences_an_older_pending_start() {
        let mut connections = PhoneConnections::default();
        connections.page_started();
        let earlier = connections.begin_renderer().unwrap();
        let id = connections.reserve(earlier).unwrap();
        let retired = connections.begin_renderer().unwrap();
        connections.retire(retired);

        assert_eq!(
            connections.take_reservation(earlier, &id),
            Err(PhoneCommandError::StaleAttempt)
        );
        assert_eq!(
            connections.reserve(retired),
            Err(PhoneCommandError::StaleAttempt)
        );
        let successor = connections.begin_renderer().unwrap();
        let successor_id = connections.reserve(successor).unwrap();
        assert_eq!(
            connections.take_reservation(successor, &successor_id),
            Ok(())
        );
    }
}
