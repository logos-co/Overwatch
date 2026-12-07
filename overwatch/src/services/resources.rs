use tracing::info;

#[derive(Debug, thiserror::Error)]
pub enum InitialStateError<StateError, OperatorError> {
    #[error("Failed to load initial state from operator: {0}")]
    Operator(OperatorError),
    #[error("Failed to create initial state from settings: {0}")]
    Settings(StateError),
}

use crate::{
    DynError,
    overwatch::handle::OverwatchHandle,
    services::{
        lifecycle::LifecycleHandle,
        relay::{InboundRelay, OutboundRelay, Relay, inbound_relay_retriever},
        service_handle::ServiceHandle,
        settings::SettingsHandle,
        state::{
            ServiceState, StateHandle, StateOperator as StateOperatorTrait, StateUpdater, fuse,
        },
        status::{StatusHandle, StatusUpdater, handle::ServiceAPI},
    },
};

/// Core resources for a `Service`.
///
/// Contains everything required to start a new
/// [`ServiceRunner`](crate::services::runner::ServiceRunner).
pub struct ServiceResources<Message, Settings, State, StateOperator, RuntimeServiceId> {
    // Overwatch
    overwatch_handle: OverwatchHandle<RuntimeServiceId>,
    // Status
    status_handle: StatusHandle,
    // Settings
    settings_handle: SettingsHandle<Settings>,
    // State
    state_handle: StateHandle<State, StateOperator, RuntimeServiceId>,
    state_updater: StateUpdater<Option<State>>,
    operator_fuse_sender: fuse::Sender,
    // Lifecycle
    lifecycle_handle: LifecycleHandle,
    // Relay
    inbound_relay: Option<InboundRelay<Message>>,
    outbound_relay: OutboundRelay<Message>,
    inbound_relay_retriever_sender: inbound_relay_retriever::Sender<Message>,
    inbound_relay_retriever_receiver: inbound_relay_retriever::Receiver<Message>,
    relay_buffer_size: usize,
}

impl<Message, Settings, State, StateOperator, RuntimeServiceId>
    ServiceResources<Message, Settings, State, StateOperator, RuntimeServiceId>
where
    RuntimeServiceId: Clone,
    Settings: Clone,
    State: ServiceState<Settings = Settings> + Clone,
    StateOperator: StateOperatorTrait<RuntimeServiceId, State = State>,
{
    #[must_use]
    pub fn new(
        settings: Settings,
        overwatch_handle: OverwatchHandle<RuntimeServiceId>,
        relay_buffer_size: usize,
    ) -> Self {
        let lifecycle_handle = LifecycleHandle::new();
        let relay = Relay::new(relay_buffer_size);
        let status_handle = StatusHandle::new();
        let state_operator = StateOperator::from_settings(&settings, overwatch_handle.clone());
        let settings_handle = SettingsHandle::new(settings);

        let (operator_fuse_sender, operator_fuse_receiver) = fuse::channel();
        let (state_handle, state_updater) =
            StateHandle::<State, StateOperator, RuntimeServiceId>::new(
                state_operator,
                None,
                operator_fuse_receiver,
            );

        let Relay {
            inbound_relay,
            outbound_relay,
            inbound_relay_retriever_sender,
            inbound_relay_retriever_receiver,
        } = relay;

        Self {
            overwatch_handle,
            status_handle,
            settings_handle,
            state_handle,
            state_updater,
            operator_fuse_sender,
            lifecycle_handle,
            inbound_relay: Some(inbound_relay),
            outbound_relay,
            inbound_relay_retriever_sender,
            inbound_relay_retriever_receiver,
            relay_buffer_size,
        }
    }

    pub const fn overwatch_handle(&self) -> &OverwatchHandle<RuntimeServiceId> {
        &self.overwatch_handle
    }

    pub const fn status_handle(&self) -> &StatusHandle {
        &self.status_handle
    }

    pub const fn settings_handle(&self) -> &SettingsHandle<Settings> {
        &self.settings_handle
    }

    pub const fn state_handle(&self) -> &StateHandle<State, StateOperator, RuntimeServiceId> {
        &self.state_handle
    }

    pub const fn state_updater(&self) -> &StateUpdater<Option<State>> {
        &self.state_updater
    }

    pub const fn lifecycle_handle(&self) -> &LifecycleHandle {
        &self.lifecycle_handle
    }

    pub const fn lifecycle_handle_mut(&mut self) -> &mut LifecycleHandle {
        &mut self.lifecycle_handle
    }

    pub const fn relay_buffer_size(&self) -> usize {
        self.relay_buffer_size
    }

    pub const fn operator_fuse_sender(&self) -> &fuse::Sender {
        &self.operator_fuse_sender
    }

    /// Whether the [`InboundRelay`] is in [`ServiceResources`], ready to be
    /// handed to the `Service`.
    #[must_use]
    pub const fn has_inbound_relay(&self) -> bool {
        self.inbound_relay.is_some()
    }

    /// Retrieves the [`InboundRelay`]'s receiver from the channel and rebuilds
    /// a new [`InboundRelay`].
    ///
    /// Only one [`InboundRelay`] exists at a time for a given `Service`. The
    /// previous one returns its receiver through the channel when it's
    /// dropped, normally when the `Service` stops. This doesn't wait for it.
    ///
    /// # Errors
    ///
    /// If the [`InboundRelay`] already exists in [`ServiceResources`], or if
    /// the previous one hasn't been dropped yet.
    pub fn rebuild_inbound_relay(&mut self) -> Result<(), DynError> {
        if self.inbound_relay.is_some() {
            return Err(DynError::from("Inbound relay already exists."));
        }
        let inbound_relay_receiver = self
            .inbound_relay_retriever_receiver
            .try_recv()
            .map_err(|error| {
                DynError::from(format!(
                    "The previous InboundRelay hasn't been dropped, so its receiver can't be retrieved: {error}"
                ))
            })?;
        let inbound_relay = InboundRelay::new(
            inbound_relay_receiver,
            self.inbound_relay_retriever_sender.clone(),
            self.relay_buffer_size(),
        );
        self.inbound_relay = Some(inbound_relay);
        Ok(())
    }

    /// Retrieves the initial state for the service.
    ///
    /// First tries to load the state from the operator (a previously saved
    /// state). If no state exists, it defaults to the initial state created
    /// from the settings. Operator errors are returned to the caller.
    ///
    /// # Errors
    ///
    /// If the operator fails to load state or the state cannot be created from
    /// settings.
    pub fn get_service_initial_state(
        &self,
    ) -> Result<State, InitialStateError<State::Error, StateOperator::LoadError>> {
        let settings = self.settings_handle.notifier().get_updated_settings();
        match StateOperator::try_load(&settings) {
            Ok(Some(loaded_state)) => {
                info!("Loaded state from Operator");
                Ok(loaded_state)
            }
            Ok(None) => {
                info!("No state found in Operator. Creating from settings.");
                State::from_settings(&settings).map_err(InitialStateError::Settings)
            }
            Err(error) => Err(InitialStateError::Operator(error)),
        }
    }

    /// Create a new [`ServiceResourcesHandle`] from the
    /// current `ServiceResources`.
    ///
    /// It requires `inbound_relay` to be set.
    ///
    /// # Errors
    ///
    /// If the [`InboundRelay`] is not set in the `ServiceResources`.
    pub fn as_handle(
        &mut self,
    ) -> Result<ServiceResourcesHandle<Message, Settings, State, RuntimeServiceId>, DynError> {
        let inbound_relay = self
            .inbound_relay
            .take()
            .ok_or_else(|| DynError::from("InboundRelay is not set in the ServiceResources."))?;

        Ok(ServiceResourcesHandle {
            inbound_relay,
            status_updater: self.status_handle.service_updater().clone(),
            overwatch_handle: self.overwatch_handle.clone(),
            settings_handle: self.settings_handle.clone(),
            state_updater: self.state_updater.clone(),
        })
    }
}

pub struct ServiceResourcesHandle<Message, Settings, State, RuntimeServiceId> {
    pub inbound_relay: InboundRelay<Message>,
    pub status_updater: StatusUpdater<ServiceAPI>,
    pub overwatch_handle: OverwatchHandle<RuntimeServiceId>,
    pub settings_handle: SettingsHandle<Settings>,
    pub state_updater: StateUpdater<Option<State>>,
}

impl<Message, Settings, State, Operator, RuntimeServiceId>
    From<&ServiceResources<Message, Settings, State, Operator, RuntimeServiceId>>
    for ServiceHandle<Message, Settings, State, Operator, RuntimeServiceId>
where
    Settings: Clone,
    State: Clone,
    Operator: Clone,
    RuntimeServiceId: Clone,
{
    fn from(
        service_resources: &ServiceResources<Message, Settings, State, Operator, RuntimeServiceId>,
    ) -> Self {
        Self::new(
            service_resources.outbound_relay.clone(),
            service_resources.settings_handle.updater().clone(),
            service_resources.status_handle.watcher().clone(),
            service_resources.state_handle.clone(),
            service_resources.lifecycle_handle.notifier().clone(),
        )
    }
}

#[cfg(test)]
mod tests {
    use async_trait::async_trait;

    use super::*;
    use crate::services::state::StateOperator;

    #[derive(Clone)]
    struct TestState;

    impl ServiceState for TestState {
        type Settings = ();
        type Error = std::convert::Infallible;

        fn from_settings(_settings: &Self::Settings) -> Result<Self, Self::Error> {
            panic!("settings fallback must not run after an operator error")
        }
    }

    #[derive(Clone)]
    struct FailingOperator;

    #[async_trait]
    impl StateOperator<()> for FailingOperator {
        type State = TestState;
        type LoadError = &'static str;

        fn try_load(
            _settings: &<Self::State as ServiceState>::Settings,
        ) -> Result<Option<Self::State>, Self::LoadError> {
            Err("recovery failed")
        }

        fn from_settings(
            _settings: &<Self::State as ServiceState>::Settings,
            _overwatch_handle: OverwatchHandle<()>,
        ) -> Self {
            Self
        }

        async fn run(&mut self, _state: Self::State) {}
    }

    #[test]
    fn operator_load_error_does_not_fall_back_to_settings() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let (sender, _receiver) = tokio::sync::mpsc::channel(1);
        let resources = ServiceResources::<(), (), TestState, FailingOperator, ()>::new(
            (),
            OverwatchHandle::new(runtime.handle().clone(), sender),
            1,
        );

        assert!(matches!(
            resources.get_service_initial_state(),
            Err(InitialStateError::Operator("recovery failed"))
        ));
    }
}
