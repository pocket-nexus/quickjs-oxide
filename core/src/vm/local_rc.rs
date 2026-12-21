//! The final decrement of a private lifetime. Publication has proved
//! that this instruction consumes the only remaining physical owner.

use crate::{Heap, Runtime, Value};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum LocalRcMode {
    /// Clear the consumed register and let the collector reclaim the object.
    #[default]
    Off,
    /// Independently check the remaining roots and leave reclamation to GC.
    Shadow,
    /// Recycle the private storage immediately.
    Release,
}

impl core::str::FromStr for LocalRcMode {
    type Err = &'static str;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "off" => Ok(Self::Off),
            "shadow" => Ok(Self::Shadow),
            "release" => Ok(Self::Release),
            _ => Err("--local-rc expects off, shadow or release"),
        }
    }
}

#[cfg(feature = "local-rc-stats")]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LocalRcStats {
    pub drops: u64,
    pub retired: u64,
}

impl Runtime {
    /// Set the policy for verified drops in this runtime.
    pub fn set_local_rc_mode(&mut self, mode: LocalRcMode) {
        self.heap_mut().vm.local_rc = mode;
    }

    #[cfg(feature = "local-rc-stats")]
    pub fn local_rc_stats(&self) -> LocalRcStats {
        self.vm_stack().local_rc_stats
    }
}

#[inline(never)]
pub(super) fn consume(heap: &mut Heap, index: usize) {
    let vm = &mut heap.vm;
    let value = core::mem::replace(&mut vm.registers[index], Value::UNDEFINED);
    if vm.local_rc == LocalRcMode::Off {
        return;
    }
    #[cfg(feature = "local-rc-stats")]
    {
        vm.local_rc_stats.drops = vm.local_rc_stats.drops.saturating_add(1);
    }
    if cfg!(any(debug_assertions, feature = "gc-stress")) || vm.local_rc == LocalRcMode::Shadow {
        assert!(value.as_object().is_some());
        assert!(
            !vm.registers[..vm.top as usize].contains(&value),
            "remaining local owner"
        );
    }
    if vm.local_rc == LocalRcMode::Release
        && let Some(object) = value.as_object()
        && heap.retire_local(object)
    {
        #[cfg(feature = "local-rc-stats")]
        {
            let retired = &mut heap.vm.local_rc_stats.retired;
            *retired = retired.saturating_add(1);
        }
    }
}
