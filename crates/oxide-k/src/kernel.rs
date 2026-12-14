//! The [`Kernel`] façade ties the three subsystems together.

use std::sync::Arc;

use crate::bus::{BusAuthority, Capability, MessageBus, Subscription};
use crate::error::Result;
use crate::module::ModuleManager;
use crate::registry::StateRegistry;

/// The Oxide micro-kernel.
///
/// Owns the [`MessageBus`], [`ModuleManager`] and [`StateRegistry`] and exposes
/// them as cheap-to-clone handles. Cloning the kernel itself is also cheap and
/// produces a handle pointing at the same underlying state.
///
/// ## Guarded by default
///
/// [`Kernel::in_memory`] and [`Kernel::with_registry`] build a
/// [guarded](MessageBus::guarded) bus. The kernel keeps the
/// [`BusAuthority`] and its module manager gives every module, in
/// [`ModuleManager::init`], a bus scoped to the module's id: the module gets
/// the commands addressed to it and may emit events as its own id, nothing
/// else. Code outside the modules (an MCP server, a CLI, a test) gets a bus
/// to talk to modules from [`Kernel::client_bus`].
///
/// A `Kernel` handle can issue capabilities, so hand modules only their bus,
/// never the kernel. [`Kernel::in_memory_unguarded`] is the explicit opt-out.
#[derive(Clone, Debug)]
pub struct Kernel {
    bus: MessageBus,
    modules: ModuleManager,
    registry: StateRegistry,
    /// `None` only for [`Kernel::in_memory_unguarded`].
    authority: Option<Arc<BusAuthority>>,
}

impl Kernel {
    /// Build a kernel with a guarded bus around `registry`; returns the
    /// kernel and a second handle to its authority.
    fn guarded_with(registry: StateRegistry) -> (Self, BusAuthority) {
        let (bus, authority) = MessageBus::guarded();
        let kept = Arc::new(authority.duplicate());
        let modules = ModuleManager::with_authority(Arc::clone(&kept));
        (
            Self {
                bus,
                modules,
                registry,
                authority: Some(kept),
            },
            authority,
        )
    }

    /// Build a kernel backed by an in-memory state registry. Intended for
    /// development, testing, and the bootstrap CLI.
    ///
    /// The bus is [guarded](MessageBus::guarded); see the
    /// [type docs](Kernel#guarded-by-default). Before 0.4 this bus was
    /// unguarded; use [`Kernel::in_memory_unguarded`] for the old behaviour.
    pub async fn in_memory() -> Result<Self> {
        let registry = StateRegistry::in_memory().await?;
        Ok(Self::guarded_with(registry).0)
    }

    /// Like [`Kernel::in_memory`], and also returns a [`BusAuthority`] for
    /// the kernel's bus (the kernel keeps its own handle to the same
    /// authority). Keep it out of module code.
    pub async fn in_memory_guarded() -> Result<(Self, BusAuthority)> {
        let registry = StateRegistry::in_memory().await?;
        Ok(Self::guarded_with(registry))
    }

    /// In-memory kernel with an [unguarded](MessageBus::unguarded) bus: no
    /// capability checks, any holder of the bus may publish anything with any
    /// `source`. The explicit opt-out; commands are still routed to their
    /// target module.
    pub async fn in_memory_unguarded() -> Result<Self> {
        let bus = MessageBus::unguarded();
        let registry = StateRegistry::in_memory().await?;
        let modules = ModuleManager::new(bus.clone());
        Ok(Self {
            bus,
            modules,
            registry,
            authority: None,
        })
    }

    /// Build a kernel backed by an on-disk state registry at `path`. The bus
    /// is [guarded](MessageBus::guarded), as for [`Kernel::in_memory`].
    pub async fn with_registry(path: &str) -> Result<Self> {
        let registry = StateRegistry::connect(path).await?;
        Ok(Self::guarded_with(registry).0)
    }

    /// Build a kernel around an already opened registry (for example one from
    /// `StateRegistry::open_encrypted`). The bus is guarded.
    pub fn with_state_registry(registry: StateRegistry) -> Self {
        Self::guarded_with(registry).0
    }

    /// Handle to the message bus (unscoped). On a guarded kernel, publishing
    /// through it is denied and its `subscribe()` sees events only; use
    /// [`Kernel::client_bus`] to send commands and [`Kernel::subscribe_all`]
    /// to watch everything.
    pub fn bus(&self) -> &MessageBus {
        &self.bus
    }

    /// Handle to the module manager.
    pub fn modules(&self) -> &ModuleManager {
        &self.modules
    }

    /// Handle to the global state registry.
    pub fn registry(&self) -> &StateRegistry {
        &self.registry
    }

    /// The kernel's bus authority, `None` on an unguarded kernel.
    pub fn authority(&self) -> Option<&BusAuthority> {
        self.authority.as_deref()
    }

    /// A bus for code outside the modules, scoped to `holder` and allowed
    /// what `capabilities` name, e.g. [`Capability::invoke`]`("mirror", "*")`
    /// to call the mirror. Its `subscribe()` sees every event (replies
    /// included) and the commands addressed to `holder`.
    ///
    /// On an unguarded kernel the capabilities are ignored (everything is
    /// allowed) and the bus is only scoped for routing.
    pub async fn client_bus(
        &self,
        holder: &str,
        capabilities: impl IntoIterator<Item = Capability>,
    ) -> MessageBus {
        match &self.authority {
            Some(authority) => authority.scoped_bus(holder, capabilities).await,
            None => self.bus.scoped_without_tokens(holder),
        }
    }

    /// Subscribe to every message on the bus, commands to every module
    /// included (a kernel-side monitor).
    pub async fn subscribe_all(&self) -> Subscription {
        match &self.authority {
            Some(authority) => authority.subscribe_all().await,
            None => self.bus.subscribe_everything().await,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bus::{Command, Envelope, Event, Message};
    use crate::module::{Module, ModuleKind, ModuleMetadata};
    use std::time::Duration;

    struct Noop(ModuleMetadata);
    #[async_trait::async_trait]
    impl Module for Noop {
        fn metadata(&self) -> ModuleMetadata {
            self.0.clone()
        }
        async fn start(&mut self) -> Result<()> {
            Ok(())
        }
        async fn stop(&mut self) -> Result<()> {
            Ok(())
        }
    }

    fn meta(id: &str) -> ModuleMetadata {
        ModuleMetadata {
            id: id.into(),
            name: id.into(),
            version: "0.0.0".into(),
            kind: ModuleKind::Native,
            description: None,
        }
    }

    #[tokio::test]
    async fn kernel_wires_subsystems() {
        let kernel = Kernel::in_memory().await.unwrap();
        // Every subsystem is reachable and the registry has been migrated.
        assert_eq!(kernel.bus().subscriber_count().await, 0);
        assert!(kernel.registry().list_modules().await.unwrap().is_empty());
        assert!(kernel.modules().list().await.is_empty());
        // S-20: guarded by default.
        assert!(kernel.bus().is_guarded());
        assert!(kernel.authority().is_some());

        let open = Kernel::in_memory_unguarded().await.unwrap();
        assert!(!open.bus().is_guarded());
        assert!(open.authority().is_none());
    }

    #[tokio::test]
    async fn guarded_kernel_checks_publishes_but_emits_lifecycle_events() {
        let (kernel, authority) = Kernel::in_memory_guarded().await.unwrap();
        let mut sub = kernel.bus().subscribe().await;

        // A module holding only the bus cannot publish...
        let err = kernel
            .bus()
            .send_command("noop", Command::Ping)
            .await
            .unwrap_err();
        assert!(matches!(err, crate::KernelError::Denied { .. }));

        // ...the kernel's own lifecycle events still flow...
        kernel
            .modules()
            .register_native(Noop(meta("noop")))
            .await
            .unwrap();
        kernel.modules().start("noop").await.unwrap();
        let env = sub.receiver.recv().await.unwrap();
        assert!(matches!(
            env.message,
            Message::Event(Event::ModuleStarted { .. })
        ));

        // ...and a token from the returned authority works on the kernel's
        // bus (it is the same authority the kernel keeps).
        let token = authority.grant("noop", Capability::new("@ping")).await;
        kernel
            .bus()
            .publish_with_capability(
                Envelope::new("noop", Message::Command(Command::Ping)),
                &token,
            )
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn client_bus_is_limited_to_its_capabilities() {
        let kernel = Kernel::in_memory().await.unwrap();
        let mut monitor = kernel.subscribe_all().await;
        let client = kernel
            .client_bus("cli", [Capability::invoke("mirror", "query")])
            .await;
        let invoke = |method: &str| Command::Invoke {
            module_id: "mirror".into(),
            method: method.into(),
            payload: serde_json::Value::Null,
        };
        client.send_command("cli", invoke("query")).await.unwrap();
        let got = tokio::time::timeout(Duration::from_secs(2), monitor.receiver.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(
            got.message,
            Message::Command(Command::Invoke { .. })
        ));
        // Another method, another source, or a forged event: denied.
        assert!(client.send_command("cli", invoke("sync")).await.is_err());
        assert!(client.send_command("other", invoke("query")).await.is_err());
        assert!(client
            .emit_event(
                "mirror",
                Event::Pong {
                    from: "mirror".into()
                }
            )
            .await
            .is_err());
    }
}
