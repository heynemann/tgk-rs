use std::collections::HashMap;

use sysinfo::{Pid, ProcessRefreshKind, ProcessesToUpdate, System};

use super::{Shared, pressure::Pressure, state::SysSample};
use crate::util::{now_ms, percent};

pub struct Sampler {
    sys: System,
}

impl Sampler {
    pub fn new() -> Option<Self> {
        System::new().ok().map(|sys| Sampler { sys })
    }

    pub fn sample(&mut self, st: &Shared) {
        let running_roots: Vec<(String, u32)> = st
            .lock()
            .unwrap()
            .entries
            .values()
            .filter(|e| e.running)
            .filter_map(|e| Some((e.id.clone(), e.child_pid?)))
            .collect();
        self.sys.refresh_cpu_usage();
        self.sys.refresh_memory();
        let usage = if running_roots.is_empty() {
            HashMap::new()
        } else {
            self.process_tree_usage(&running_roots)
        };
        let total = self.sys.total_memory();
        let sample = SysSample {
            ts: now_ms(),
            cpu: f64::from(self.sys.global_cpu_usage()),
            mem: percent(self.sys.used_memory(), total),
            mem_used: total.saturating_sub(self.sys.available_memory()),
            swap: self.sys.used_swap(),
            pressure: Pressure::read(),
        };
        let ncpu = self.sys.cpus().len();
        st.lock()
            .unwrap()
            .record_sample(sample, &usage, ncpu, total);
    }

    fn process_tree_usage(&mut self, roots: &[(String, u32)]) -> HashMap<String, (f64, u64)> {
        self.sys.refresh_processes_specifics(
            ProcessesToUpdate::All,
            true,
            ProcessRefreshKind::nothing()
                .with_cpu()
                .with_memory()
                .without_tasks(),
        );
        let mut children: HashMap<Pid, Vec<Pid>> = HashMap::new();
        for (pid, p) in self.sys.processes() {
            if let Some(parent) = p.parent() {
                children.entry(parent).or_default().push(*pid);
            }
        }
        roots
            .iter()
            .map(|(id, root)| {
                let (mut cpu, mut rss) = (0.0, 0);
                let mut stack = vec![Pid::from_u32(*root)];
                while let Some(pid) = stack.pop() {
                    if let Some(p) = self.sys.process(pid) {
                        cpu += f64::from(p.cpu_usage());
                        rss += p.memory();
                    }
                    stack.extend(children.get(&pid).into_iter().flatten());
                }
                (id.clone(), (cpu, rss))
            })
            .collect()
    }
}
