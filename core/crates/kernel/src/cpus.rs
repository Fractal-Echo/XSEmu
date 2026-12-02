//! The console's CPU on the host's: which host logical processors each of the title's runs on
//! (docs/core/ARCHITECTURE.md, section 3.1).
//!
//! A title sees 7 cores, or 14 logical processors with SMT on, and pins its threads with plain
//! affinity masks, a bit per logical processor. The plan gives each title core a host physical
//! core of its own where the PC has enough, the fastest first, with the title's SMT pairs on the
//! two siblings of one host core. The host cores left over are the Core's; with none left, the
//! Core's threads share the last two title cores, as the console's OS does.

/// The cores a title sees.
pub const TITLE_CORES: usize = 7;

/// One host physical core, as the host reports it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HostCore {
    pub group: u16,
    /// Its logical processors, by number within the group.
    pub logical: Vec<u8>,
    /// Higher is faster (performance cores on hybrid CPUs); all equal elsewhere.
    pub efficiency: u8,
}

/// Where the title's logical processors run: one host mask, in one processor group, per title
/// logical processor.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Cpus {
    group: u16,
    title: Vec<u64>,
    core: u64,
}

impl Cpus {
    /// Plans the title's processors on `host`'s cores, in the group with the most of them.
    pub fn plan(host: &[HostCore], smt: bool) -> Cpus {
        let group = (0..=host.iter().map(|c| c.group).max().unwrap_or(0))
            .max_by_key(|g| (host.iter().filter(|c| c.group == *g).count(), std::cmp::Reverse(*g)))
            .unwrap_or(0);
        let mut cores: Vec<&HostCore> = host.iter().filter(|c| c.group == group && !c.logical.is_empty()).collect();
        cores.sort_by_key(|c| c.logical[0]);
        let first = cores.first().map(|c| c.logical[0]);
        // The fastest cores first; the group's first core last, since the host's own work lands
        // there most.
        cores.sort_by_key(|c| (std::cmp::Reverse(c.efficiency), Some(c.logical[0]) == first, c.logical[0]));
        let bit = |lp: u8| 1u64 << lp;
        let whole = |c: &HostCore| c.logical.iter().fold(0, |m, &lp| m | bit(lp));
        let title: Vec<u64> = if cores.is_empty() {
            vec![u64::MAX; if smt { 2 * TITLE_CORES } else { TITLE_CORES }]
        } else {
            (0..TITLE_CORES)
                .flat_map(|k| {
                    let c = cores[k % cores.len()];
                    if smt {
                        let sibling = |n: usize| bit(c.logical[n.min(c.logical.len() - 1)]);
                        vec![sibling(0), sibling(1)]
                    } else {
                        vec![whole(c)]
                    }
                })
                .collect()
        };
        let spare = cores.iter().skip(TITLE_CORES).fold(0, |m, c| m | whole(c));
        let shared = |k: usize| cores.get(k % cores.len().max(1)).map_or(0, |c| whole(c));
        let core = if spare != 0 { spare } else { shared(TITLE_CORES - 2) | shared(TITLE_CORES - 1) };
        Cpus { group, title, core }
    }

    /// The title's logical processors: 7, or 14 with SMT on.
    pub fn count(&self) -> usize {
        self.title.len()
    }

    /// The processor group every title thread runs in.
    pub fn group(&self) -> u16 {
        self.group
    }

    /// The mask with every title processor's bit.
    pub fn title_mask(&self) -> u64 {
        (1u64 << self.count()) - 1
    }

    /// The host processors the Core's own threads run on.
    pub fn core_mask(&self) -> u64 {
        self.core
    }

    /// The host mask for a title mask, or `None` if it is empty or names a processor the title
    /// doesn't have.
    pub fn to_host(&self, title: u64) -> Option<u64> {
        if title == 0 || title & !self.title_mask() != 0 {
            return None;
        }
        Some(self.title.iter().enumerate().filter(|(k, _)| title & (1 << k) != 0).fold(0, |m, (_, h)| m | h))
    }

    /// The title mask for a host mask in the title's group: each title processor that runs on any
    /// of its host processors.
    pub fn to_title(&self, host: u64) -> u64 {
        self.title.iter().enumerate().filter(|(_, h)| *h & host != 0).fold(0, |m, (k, _)| m | (1 << k))
    }

    /// The title processor a host processor of the title's group counts as, for a thread whose
    /// title mask is `within`: the first of its processors whose host mask holds it (title
    /// processors can share a host core), else the first of any, else the last (a processor the
    /// title doesn't have runs the Core's threads, next to the last title cores).
    pub fn title_number(&self, host: u8, within: u64) -> u32 {
        let holds = |k: &usize| self.title[*k] & (1u64 << host) != 0;
        let found = (0..self.count()).filter(holds).find(|k| within & (1 << k) != 0).or_else(|| (0..self.count()).find(holds));
        found.unwrap_or(self.count() - 1) as u32
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cores(n: u8, siblings: u8) -> Vec<HostCore> {
        (0..n).map(|c| HostCore { group: 0, logical: (0..siblings).map(|s| c * siblings + s).collect(), efficiency: 0 }).collect()
    }

    #[test]
    fn eight_cores_with_smt_give_the_title_seven_whole_cores_and_the_first_to_the_core() {
        let cpus = Cpus::plan(&cores(8, 2), false);
        assert_eq!(cpus.count(), 7);
        assert_eq!(cpus.to_host(0b1), Some(0b1100), "title core 0 is host core 1, both siblings");
        assert_eq!(cpus.to_host(0b100_0000), Some(0b11 << 14));
        assert_eq!(cpus.to_host(cpus.title_mask()), Some(0xfffc));
        assert_eq!(cpus.core_mask(), 0b11, "the first host core is the Core's");
        assert_eq!(cpus.to_title(0xffff), 0x7f);
        assert_eq!(cpus.to_title(0b11), 0, "the Core's core runs no title processor");
        assert_eq!(cpus.title_number(15, cpus.title_mask()), 6);
        assert_eq!(cpus.title_number(0, cpus.title_mask()), 6, "the Core's processors count as the last title core");
    }

    #[test]
    fn with_smt_on_a_title_pair_is_the_two_siblings_of_one_host_core() {
        let cpus = Cpus::plan(&cores(8, 2), true);
        assert_eq!(cpus.count(), 14);
        assert_eq!((cpus.to_host(0b01), cpus.to_host(0b10)), (Some(0b0100), Some(0b1000)));
        assert_eq!(cpus.to_title(0b1100), 0b11);
        assert_eq!(cpus.title_number(3, cpus.title_mask()), 1);
        let one_sibling = Cpus::plan(&cores(8, 1), true);
        assert_eq!(one_sibling.to_host(0b11), Some(0b10), "without host SMT both of a pair share the core");
    }

    #[test]
    fn invalid_title_masks_are_refused() {
        let cpus = Cpus::plan(&cores(8, 2), false);
        assert_eq!(cpus.to_host(0), None);
        assert_eq!(cpus.to_host(1 << 7), None, "an eighth core the title doesn't have");
    }

    #[test]
    fn fewer_host_cores_than_the_title_has_are_shared_and_the_core_shares_the_last_two() {
        let cpus = Cpus::plan(&cores(4, 2), false);
        assert_eq!(cpus.count(), 7);
        assert_eq!(cpus.to_host(0b1), Some(0b1100), "host core 0 goes last");
        assert_eq!(cpus.to_host(0b1000), Some(0b11));
        assert_eq!(cpus.to_host(0b1_0000), Some(0b1100), "title core 4 wraps round to the first");
        assert_eq!(cpus.core_mask(), 0b1100_0000 | 0b11_0000, "title cores 5 and 6: host cores 3 and 2");
        assert_eq!(cpus.title_number(2, cpus.title_mask()), 0, "title cores 0 and 4 share host core 1");
        assert_eq!(cpus.title_number(2, 0b1_0000), 4, "a thread pinned to title core 4 is on 4");
        assert_eq!(cpus.title_number(2, 0b10), 0, "pinned elsewhere, the first sharing title core");
    }

    #[test]
    fn performance_cores_come_first_on_hybrid_cpus() {
        let mut host = cores(4, 2);
        host.extend((0..8).map(|n| HostCore { group: 0, logical: vec![8 + n], efficiency: 0 }));
        for c in &mut host[..4] {
            c.efficiency = 1;
        }
        let cpus = Cpus::plan(&host, false);
        assert_eq!(cpus.to_host(0b111), Some(0b1111_1100), "P-cores 1-3");
        assert_eq!(cpus.to_host(0b1000), Some(0b11), "then P-core 0, the group's first, before any E-core");
        assert_eq!(cpus.to_host(0b111_0000), Some(0b111 << 8));
        assert_eq!(cpus.core_mask(), 0b1_1111 << 11, "the E-cores left over");
    }

    #[test]
    fn the_title_runs_in_the_largest_group() {
        let mut host = cores(4, 2);
        host.extend((0..8u8).map(|c| HostCore { group: 1, logical: vec![c * 2, c * 2 + 1], efficiency: 0 }));
        let cpus = Cpus::plan(&host, false);
        assert_eq!(cpus.group(), 1);
        assert_eq!(cpus.to_host(cpus.title_mask()), Some(0xfffc));
    }

    #[test]
    fn no_host_topology_gives_every_processor() {
        let cpus = Cpus::plan(&[], false);
        assert_eq!((cpus.count(), cpus.to_host(1)), (7, Some(u64::MAX)));
    }
}
