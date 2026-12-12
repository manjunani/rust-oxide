//! The [`Kernel`] façade ties the three subsystems together.

use crate::bus::{BusAuthority, MessageBus};
use crate::error::Result;
use crate::module::ModuleManager;
use crate::registry::StateRegistry;

/// The Oxide micro-kernel.
///
/// Owns the [`MessageBus`], [`ModuleManager`] and [`StateRegistry`] and exposes
/// them as cheap-to-clone handles. Cloning the kernel itself is also cheap and
/// produces a handle pointing at the same underlying state.
#[derive(Clone, Debug)]
pub struct Kernel {
    bus: MessageBus,
    modules: ModuleManager,
    registry: StateRegistry,
}

impl Kernel {
    /// Build a kernel backed by an in-memory state registry. Intended for
    /// development, testing, and the bootstrap CLI.
    ///
    /// The bus is [unguarded](MessageBus::unguarded): no capability checks.
    /// Use [`Kernel::in_memory_guarded`] to get a capability-checked bus.
    pub async fn in_memory() -> Result<Self> {
        let bus = MessageBus::new();
        let registry = StateRegistry::in_memory().await?;
        let modules = ModuleManager::new(bus.clone());
        Ok(Self {
            bus,
            modules,
            registry,
        })
    }

    /// Like [`Kernel::in_memory`], but the bus is
    /// [guarded](MessageBus::guarded): every publish needs a
    /// [`CapabilityToken`](crate::bus::CapabilityToken). The returned
    /// [`BusAuthority`] is the only handle that can issue tokens; keep it out
    /// of module code. Lifecycle events from the module manager are still
    /// emitted by the kernel itself.
    pub async fn in_memory_guarded() -> Result<(Self, BusAuthority)> {
        let (bus, authority) = MessageBus::guarded();
        let registry = StateRegistry::in_memory().await?;
        let modules = ModuleManager::new(bus.clone());
        Ok((
            Self {
                bus,
                modules,
                registry,
            },
            authority,
        ))
    }

    /// Build a kernel backed by an on-disk state registry at `path`. The bus
    /// is [unguarded](MessageBus::unguarded).
    pub async fn with_registry(path: &str) -> Result<Self> {
        let bus = MessageBus::new();
        let registry = StateRegistry::connect(path).await?;
        let modules = ModuleManager::new(bus.clone());
        Ok(Self {
            bus,
            modules,
            registry,
        })
    }

    /// Handle to the message bus.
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
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn kernel_wires_subsystems() {
        let kernel = Kernel::in_memory().await.unwrap();
        // Every subsystem is reachable and the registry has been migrated.
        assert_eq!(kernel.bus().subscriber_count().await, 0);
        assert!(kernel.registry().list_modules().await.unwrap().is_empty());
        assert!(kernel.modules().list().await.is_empty());
        assert!(!kernel.bus().is_guarded());
    }

    #[tokio::test]
    async fn guarded_kernel_checks_publishes_but_emits_lifecycle_events() {
        use crate::bus::{Capability, Command, Envelope, Event, Message};
        use crate::module::{Module, ModuleKind, ModuleMetadata};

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
        let meta = ModuleMetadata {
            id: "noop".into(),
            name: "Noop".into(),
            version: "0.0.0".into(),
            kind: ModuleKind::Native,
            description: None,
        };
        kernel.modules().register_native(Noop(meta)).await.unwrap();
        kernel.modules().start("noop").await.unwrap();
        let env = sub.receiver.recv().await.unwrap();
        assert!(matches!(
            env.message,
            Message::Event(Event::ModuleStarted { .. })
        ));

        // ...and a token from the authority lets the module publish.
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
}
