use core::{
    sync::atomic::{AtomicBool, Ordering},
    time::Duration,
};
use std::sync::Mutex;

use async_trait::async_trait;
use overwatch::{
    DynError, OpaqueServiceResourcesHandle,
    overwatch::{OverwatchRunner, Shutdown},
    services::{
        ServiceCore, ServiceData,
        state::{NoOperator, NoState},
    },
};
use overwatch_derive::derive_services;
use tokio::{sync::oneshot, time::timeout};

/// Bounds the operations that must not hang.
const NO_HANG_TIMEOUT: Duration = Duration::from_secs(10);

/// Releases the `InboundRelay` that [`RelayHolderService`] handed to another
/// task.
static RELAY_RELEASE: Mutex<Option<oneshot::Sender<()>>> = Mutex::new(None);
/// Whether [`FailingInitService`] fails to initialise.
static INIT_FAILS: AtomicBool = AtomicBool::new(true);

/// Hands its `InboundRelay` to another task, which keeps it until it's
/// released.
struct RelayHolderService;

impl ServiceData for RelayHolderService {
    type Settings = ();
    type State = NoState<Self::Settings>;
    type StateOperator = NoOperator<Self::State>;
    type Message = ();
}

#[async_trait]
impl ServiceCore<RuntimeServiceId> for RelayHolderService {
    fn init(
        service_resources_handle: OpaqueServiceResourcesHandle<Self, RuntimeServiceId>,
        _initial_state: Self::State,
    ) -> Result<Self, DynError> {
        let inbound_relay = service_resources_handle.inbound_relay;
        let (release_sender, release_receiver) = oneshot::channel();
        tokio::spawn(async move {
            let _ = release_receiver.await;
            drop(inbound_relay);
        });
        *RELAY_RELEASE
            .lock()
            .expect("Failed to lock the relay release") = Some(release_sender);
        Ok(Self)
    }

    async fn run(self) -> Result<(), DynError> {
        core::future::pending().await
    }
}

/// Fails to initialise while [`INIT_FAILS`] is set.
struct FailingInitService;

impl ServiceData for FailingInitService {
    type Settings = ();
    type State = NoState<Self::Settings>;
    type StateOperator = NoOperator<Self::State>;
    type Message = ();
}

#[async_trait]
impl ServiceCore<RuntimeServiceId> for FailingInitService {
    fn init(
        _service_resources_handle: OpaqueServiceResourcesHandle<Self, RuntimeServiceId>,
        _initial_state: Self::State,
    ) -> Result<Self, DynError> {
        if INIT_FAILS.load(Ordering::SeqCst) {
            return Err(DynError::from("Initialisation failed."));
        }
        Ok(Self)
    }

    async fn run(self) -> Result<(), DynError> {
        core::future::pending().await
    }
}

#[derive_services(panic_policy = Shutdown)]
struct App {
    relay_holder_service: RelayHolderService,
    failing_init_service: FailingInitService,
}

const fn settings() -> AppServiceSettings {
    AppServiceSettings {
        relay_holder_service: (),
        failing_init_service: (),
    }
}

#[test]
fn start_waits_for_held_inbound_relay() {
    let overwatch = OverwatchRunner::<App>::run(settings(), None).expect("Failed to run overwatch");
    let handle = overwatch.handle();
    let runtime = handle.runtime();

    runtime.block_on(async {
        handle
            .start_service::<RelayHolderService>()
            .await
            .expect("Failed to start the service");

        // Stopping doesn't wait for the `InboundRelay` that another task holds.
        timeout(NO_HANG_TIMEOUT, handle.stop_service::<RelayHolderService>())
            .await
            .expect("Stopping the service shouldn't hang")
            .expect("Failed to stop the service");

        // Without its `InboundRelay`, the service can't start again.
        timeout(
            NO_HANG_TIMEOUT,
            handle.start_service::<RelayHolderService>(),
        )
        .await
        .expect("Starting the service shouldn't hang")
        .expect_err("The service shouldn't start while its InboundRelay is held");

        // Once the `InboundRelay` is dropped, the service starts again.
        RELAY_RELEASE
            .lock()
            .expect("Failed to lock the relay release")
            .take()
            .expect("The service should have handed its InboundRelay over")
            .send(())
            .expect("Failed to release the InboundRelay");
        handle
            .start_service::<RelayHolderService>()
            .await
            .expect("Failed to start the service again");
    });

    let _ = runtime.block_on(handle.shutdown());
    overwatch
        .blocking_wait_finished()
        .expect("Overwatch should finish without a service panic.");
}

#[test]
fn failed_init_allows_another_start() {
    let overwatch = OverwatchRunner::<App>::run(settings(), None).expect("Failed to run overwatch");
    let handle = overwatch.handle();
    let runtime = handle.runtime();

    runtime.block_on(async {
        timeout(
            NO_HANG_TIMEOUT,
            handle.start_service::<FailingInitService>(),
        )
        .await
        .expect("Starting the service shouldn't hang")
        .expect_err("The service shouldn't start when it fails to initialise");

        INIT_FAILS.store(false, Ordering::SeqCst);
        handle
            .start_service::<FailingInitService>()
            .await
            .expect("Failed to start the service once it initialises");
    });

    let _ = runtime.block_on(handle.shutdown());
    overwatch
        .blocking_wait_finished()
        .expect("Overwatch should finish without a service panic.");
}
