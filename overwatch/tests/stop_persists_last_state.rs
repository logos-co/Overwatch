use core::{
    convert::Infallible,
    sync::atomic::{AtomicUsize, Ordering},
    time::Duration,
};

use async_trait::async_trait;
use overwatch::{
    DynError, OpaqueServiceResourcesHandle,
    overwatch::{OverwatchHandle, OverwatchRunner, Shutdown},
    services::{
        ServiceCore, ServiceData,
        state::{ServiceState, StateOperator},
    },
};
use overwatch_derive::derive_services;
use tokio::time::sleep;

/// The last value the `Service` set its state to.
static LAST_UPDATED: AtomicUsize = AtomicUsize::new(0);
/// The last value the `StateOperator` processed.
static LAST_PROCESSED: AtomicUsize = AtomicUsize::new(0);

#[derive(Clone)]
struct CounterState(usize);

impl ServiceState for CounterState {
    type Settings = ();
    type Error = Infallible;

    fn from_settings(_settings: &Self::Settings) -> Result<Self, Self::Error> {
        Ok(Self(0))
    }
}

/// Takes a while to process each state, as a write to disk would.
#[derive(Clone)]
struct SlowOperator;

#[async_trait]
impl<RuntimeServiceId> StateOperator<RuntimeServiceId> for SlowOperator {
    type State = CounterState;
    type LoadError = Infallible;

    fn try_load(_settings: &()) -> Result<Option<Self::State>, Self::LoadError> {
        Ok(None)
    }

    fn from_settings(_settings: &(), _overwatch_handle: OverwatchHandle<RuntimeServiceId>) -> Self {
        Self
    }

    async fn run(&mut self, state: Self::State) {
        sleep(Duration::from_millis(100)).await;
        LAST_PROCESSED.store(state.0, Ordering::SeqCst);
    }
}

/// Updates its state every millisecond until it's stopped.
struct CounterService {
    service_resources_handle: OpaqueServiceResourcesHandle<Self, RuntimeServiceId>,
}

impl ServiceData for CounterService {
    type Settings = ();
    type State = CounterState;
    type StateOperator = SlowOperator;
    type Message = ();
}

#[async_trait]
impl ServiceCore<RuntimeServiceId> for CounterService {
    fn init(
        service_resources_handle: OpaqueServiceResourcesHandle<Self, RuntimeServiceId>,
        _initial_state: Self::State,
    ) -> Result<Self, DynError> {
        Ok(Self {
            service_resources_handle,
        })
    }

    async fn run(self) -> Result<(), DynError> {
        for value in 1..=usize::MAX {
            self.service_resources_handle
                .state_updater
                .update(Some(CounterState(value)));
            LAST_UPDATED.store(value, Ordering::SeqCst);
            sleep(Duration::from_millis(1)).await;
        }
        Ok(())
    }
}

#[derive_services(panic_policy = Shutdown)]
struct App {
    counter_service: CounterService,
}

#[test]
fn stop_persists_last_state() {
    let settings = AppServiceSettings {
        counter_service: (),
    };
    let overwatch = OverwatchRunner::<App>::run(settings, None).expect("Failed to run overwatch");
    let handle = overwatch.handle();
    let runtime = handle.runtime();

    runtime.block_on(async {
        handle
            .start_service::<CounterService>()
            .await
            .expect("Failed to start the service");
        sleep(Duration::from_millis(300)).await;
        handle
            .stop_service::<CounterService>()
            .await
            .expect("Failed to stop the service");
    });

    // Stopping returns once the `StateOperator` has processed the last state.
    let last_updated = LAST_UPDATED.load(Ordering::SeqCst);
    assert_ne!(
        last_updated, 0,
        "The service should have updated its state."
    );
    assert_eq!(
        LAST_PROCESSED.load(Ordering::SeqCst),
        last_updated,
        "The StateOperator should have processed the service's last state."
    );

    let _ = runtime.block_on(handle.shutdown());
    overwatch
        .blocking_wait_finished()
        .expect("Overwatch should finish without a service panic.");
}
