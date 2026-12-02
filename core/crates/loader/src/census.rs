//! The census of a title's imports by module: how many the kernel implements, which ones trap, and
//! which ones are delay-loaded. It's the list Phase 3 works through, and what `inspect` prints.

use std::collections::BTreeMap;
use std::fmt;

use crate::Binding;
use crate::imports::{Import, Symbol};

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ModuleCensus {
    pub bound: usize,
    pub trapped: Vec<Symbol>,
    pub delayed: Vec<Symbol>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Census {
    pub modules: BTreeMap<String, ModuleCensus>,
}

impl Census {
    pub(crate) fn add(&mut self, import: &Import, binding: Binding) {
        let m = self.modules.entry(import.module.clone()).or_default();
        match binding {
            Binding::Bound(_) => m.bound += 1,
            Binding::Trap(_) => m.trapped.push(import.symbol.clone()),
        }
    }

    pub(crate) fn add_delay(&mut self, import: &Import) {
        self.modules.entry(import.module.clone()).or_default().delayed.push(import.symbol.clone());
    }

    pub fn bound(&self) -> usize {
        self.modules.values().map(|m| m.bound).sum()
    }

    pub fn trapped(&self) -> usize {
        self.modules.values().map(|m| m.trapped.len()).sum()
    }

    pub fn delayed(&self) -> usize {
        self.modules.values().map(|m| m.delayed.len()).sum()
    }
}

/// One line of totals, then a line per module with its counts and the functions that trap or are
/// delay-loaded.
impl fmt::Display for Census {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        writeln!(
            f,
            "imports: {} modules, {} bound, {} unresolved, {} delay-loaded",
            self.modules.len(),
            self.bound(),
            self.trapped(),
            self.delayed()
        )?;
        for (name, m) in &self.modules {
            writeln!(f, "  {name}: {} bound, {} unresolved, {} delay-loaded", m.bound, m.trapped.len(), m.delayed.len())?;
            for s in &m.trapped {
                writeln!(f, "    unresolved {s}")?;
            }
            for s in &m.delayed {
                writeln!(f, "    delay {s}")?;
            }
        }
        Ok(())
    }
}
