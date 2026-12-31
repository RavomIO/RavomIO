//! Explicit task dependency DAG runner for parallel preparation and serial commit.
//!
//! Inspired by `iced::Task`'s distinction between concurrent `batch` and sequential
//! `chain` operations, this module lets host/toolchain pipelines declare asset
//! preparation dependencies independently of UI rendering.
//!
//! Key guarantees:
//! - Bounded worker pool (`max_workers >= 1`), safe even with a single worker (no deadlock).
//! - Independent tasks still run to completion when another branch fails.
//! - Tasks depending on a failed or skipped task are skipped, preventing partial commits.
//! - Final outputs and manifests are ordered deterministically by [`TaskId`], independent
//!   of task completion order.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;

/// Unique identifier for a task in a [`TaskDag`].
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct TaskId(pub String);

impl TaskId {
    /// Creates a new task identifier.
    pub fn new(id: impl Into<String>) -> Self {
        Self(id.into())
    }

    /// Returns the identifier string slice.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl From<&str> for TaskId {
    fn from(s: &str) -> Self {
        Self::new(s)
    }
}

impl From<String> for TaskId {
    fn from(s: String) -> Self {
        Self(s)
    }
}

/// Errors produced while building or validating a [`TaskDag`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TaskDagError {
    /// Two tasks were registered with the same [`TaskId`].
    DuplicateTask(TaskId),
    /// A task declared a dependency on an unknown [`TaskId`].
    MissingDependency {
        /// Task declaring the missing dependency.
        task: TaskId,
        /// Missing dependency identifier.
        dependency: TaskId,
    },
    /// The dependency graph contains a cycle.
    Cycle,
}

/// Outcome of an individual task in a [`TaskDag`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TaskOutcome<T> {
    /// Task succeeded and produced a value.
    Succeeded(T),
    /// Task failed with an error message.
    Failed(String),
    /// Task was skipped because one or more of its dependencies failed or were skipped.
    Skipped {
        /// Dependencies that prevented this task from running.
        failed_deps: Vec<TaskId>,
    },
}

/// Trace event recorded during DAG execution.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TaskEvent {
    /// A task began running on a worker.
    Started(TaskId),
    /// A task finished with success.
    Succeeded(TaskId),
    /// A task finished with failure.
    Failed(TaskId, String),
    /// A task was skipped due to upstream failure.
    Skipped(TaskId),
}

/// Result of executing a [`TaskDag`].
#[derive(Debug, Clone)]
pub struct TaskDagReport<T> {
    /// Per-task outcomes keyed deterministically by [`TaskId`].
    pub outcomes: BTreeMap<TaskId, TaskOutcome<T>>,
    /// Chronological trace of execution events.
    pub events: Vec<TaskEvent>,
    /// Peak number of concurrently executing tasks observed.
    pub max_concurrency_observed: usize,
}

impl<T> TaskDagReport<T> {
    /// Returns the output of `id` if it succeeded.
    pub fn output(&self, id: &TaskId) -> Option<&T> {
        match self.outcomes.get(id) {
            Some(TaskOutcome::Succeeded(val)) => Some(val),
            _ => None,
        }
    }

    /// Returns `true` if every task in the DAG succeeded.
    pub fn all_succeeded(&self) -> bool {
        self.outcomes
            .values()
            .all(|o| matches!(o, TaskOutcome::Succeeded(_)))
    }
}

type TaskFn<T> = Box<dyn FnOnce(&BTreeMap<TaskId, T>) -> Result<T, String> + Send>;

struct TaskNode<T> {
    id: TaskId,
    deps: Vec<TaskId>,
    action: TaskFn<T>,
}

/// Declarative task dependency graph supporting parallel preparation and serial commit.
pub struct TaskDag<T> {
    nodes: BTreeMap<TaskId, TaskNode<T>>,
}

impl<T: Clone + Send + 'static> Default for TaskDag<T> {
    fn default() -> Self {
        Self::new()
    }
}

impl<T: Clone + Send + 'static> TaskDag<T> {
    /// Creates an empty [`TaskDag`].
    pub fn new() -> Self {
        Self {
            nodes: BTreeMap::new(),
        }
    }

    /// Registers a task with explicit dependencies.
    ///
    /// Tasks with no dependencies (or whose dependencies are already satisfied) may
    /// execute in parallel up to the configured worker limit.
    pub fn add_task<I, D, F>(&mut self, id: impl Into<TaskId>, deps: I, action: F) -> Result<(), TaskDagError>
    where
        I: IntoIterator<Item = D>,
        D: Into<TaskId>,
        F: FnOnce(&BTreeMap<TaskId, T>) -> Result<T, String> + Send + 'static,
    {
        let id = id.into();
        if self.nodes.contains_key(&id) {
            return Err(TaskDagError::DuplicateTask(id));
        }
        let mut unique_deps = BTreeSet::new();
        for d in deps {
            unique_deps.insert(d.into());
        }
        self.nodes.insert(
            id.clone(),
            TaskNode {
                id,
                deps: unique_deps.into_iter().collect(),
                action: Box::new(action),
            },
        );
        Ok(())
    }

    /// Validates that all dependencies exist and the graph is acyclic.
    pub fn validate(&self) -> Result<(), TaskDagError> {
        let mut indegree: BTreeMap<&TaskId, usize> = BTreeMap::new();
        let mut dependents: BTreeMap<&TaskId, Vec<&TaskId>> = BTreeMap::new();

        for node in self.nodes.values() {
            indegree.entry(&node.id).or_insert(0);
            for dep in &node.deps {
                if !self.nodes.contains_key(dep) {
                    return Err(TaskDagError::MissingDependency {
                        task: node.id.clone(),
                        dependency: dep.clone(),
                    });
                }
                *indegree.entry(&node.id).or_insert(0) += 1;
                dependents.entry(dep).or_default().push(&node.id);
            }
        }

        let mut queue: VecDeque<&TaskId> = indegree
            .iter()
            .filter_map(|(&id, &deg)| (deg == 0).then_some(id))
            .collect();
        let mut visited = 0usize;

        while let Some(id) = queue.pop_front() {
            visited += 1;
            if let Some(children) = dependents.get(id) {
                for &child in children {
                    if let Some(deg) = indegree.get_mut(child) {
                        *deg -= 1;
                        if *deg == 0 {
                            queue.push_back(child);
                        }
                    }
                }
            }
        }

        if visited != self.nodes.len() {
            return Err(TaskDagError::Cycle);
        }
        Ok(())
    }

    /// Executes the DAG using at most `max_workers` concurrent worker threads.
    ///
    /// `max_workers` is clamped to at least `1` so single-worker execution always
    /// makes progress without deadlock.
    pub fn execute(self, max_workers: usize) -> Result<TaskDagReport<T>, TaskDagError> {
        self.validate()?;

        let worker_count = max_workers.max(1).min(self.nodes.len().max(1));

        let mut indegree: BTreeMap<TaskId, usize> = BTreeMap::new();
        let mut dependents: BTreeMap<TaskId, Vec<TaskId>> = BTreeMap::new();
        let mut deps_map: BTreeMap<TaskId, Vec<TaskId>> = BTreeMap::new();
        let mut actions: BTreeMap<TaskId, TaskFn<T>> = BTreeMap::new();

        for (id, node) in self.nodes {
            indegree.insert(id.clone(), node.deps.len());
            for dep in &node.deps {
                dependents.entry(dep.clone()).or_default().push(id.clone());
            }
            deps_map.insert(id.clone(), node.deps);
            actions.insert(id, node.action);
        }

        let mut ready = VecDeque::new();
        for (id, &deg) in &indegree {
            if deg == 0 {
                ready.push_back(id.clone());
            }
        }

        let state = Arc::new((
            Mutex::new(SchedulerState {
                total: actions.len(),
                finished: 0,
                active: 0,
                max_active: 0,
                ready,
                indegree,
                dependents,
                deps_map,
                actions,
                succeeded_outputs: BTreeMap::new(),
                outcomes: BTreeMap::new(),
                events: Vec::new(),
            }),
            Condvar::new(),
        ));

        let mut handles = Vec::with_capacity(worker_count);
        for _ in 0..worker_count {
            let shared = Arc::clone(&state);
            handles.push(thread::spawn(move || worker_loop(shared)));
        }

        for handle in handles {
            let _ = handle.join();
        }

        let mut guard = state.0.lock().expect("scheduler mutex poisoned");
        let outcomes = std::mem::take(&mut guard.outcomes);
        let events = std::mem::take(&mut guard.events);
        let max_concurrency_observed = guard.max_active;

        Ok(TaskDagReport {
            outcomes,
            events,
            max_concurrency_observed,
        })
    }
}

struct SchedulerState<T> {
    total: usize,
    finished: usize,
    active: usize,
    max_active: usize,
    ready: VecDeque<TaskId>,
    indegree: BTreeMap<TaskId, usize>,
    dependents: BTreeMap<TaskId, Vec<TaskId>>,
    deps_map: BTreeMap<TaskId, Vec<TaskId>>,
    actions: BTreeMap<TaskId, TaskFn<T>>,
    succeeded_outputs: BTreeMap<TaskId, T>,
    outcomes: BTreeMap<TaskId, TaskOutcome<T>>,
    events: Vec<TaskEvent>,
}

impl<T: Clone> SchedulerState<T> {
    fn mark_skipped_if_blocked(&mut self, id: &TaskId) -> bool {
        let failed_deps: Vec<TaskId> = self
            .deps_map
            .get(id)
            .map(|deps| {
                deps.iter()
                    .filter(|d| !matches!(self.outcomes.get(*d), Some(TaskOutcome::Succeeded(_))))
                    .cloned()
                    .collect()
            })
            .unwrap_or_default();

        if failed_deps.is_empty() {
            return false;
        }

        let _ = self.actions.remove(id);
        self.outcomes
            .insert(id.clone(), TaskOutcome::Skipped { failed_deps });
        self.events.push(TaskEvent::Skipped(id.clone()));
        self.finished += 1;
        self.propagate_dependents(id);
        true
    }

    fn propagate_dependents(&mut self, completed: &TaskId) {
        let children = self.dependents.remove(completed).unwrap_or_default();
        for child in children {
            if let Some(deg) = self.indegree.get_mut(&child) {
                *deg -= 1;
                if *deg == 0 && !self.mark_skipped_if_blocked(&child) {
                    self.ready.push_back(child);
                }
            }
        }
    }

    fn snapshot_deps(&self, id: &TaskId) -> BTreeMap<TaskId, T> {
        let mut out = BTreeMap::new();
        if let Some(deps) = self.deps_map.get(id) {
            for dep in deps {
                if let Some(val) = self.succeeded_outputs.get(dep) {
                    out.insert(dep.clone(), val.clone());
                }
            }
        }
        out
    }
}

fn worker_loop<T: Clone + Send + 'static>(shared: Arc<(Mutex<SchedulerState<T>>, Condvar)>) {
    let (lock, cvar) = &*shared;
    loop {
        let (task_id, action, dep_outputs) = {
            let mut st = lock.lock().expect("scheduler mutex poisoned");
            loop {
                if let Some(id) = st.ready.pop_front() {
                    if let Some(action) = st.actions.remove(&id) {
                        st.active += 1;
                        if st.active > st.max_active {
                            st.max_active = st.active;
                        }
                        st.events.push(TaskEvent::Started(id.clone()));
                        let dep_outputs = st.snapshot_deps(&id);
                        break (id, action, dep_outputs);
                    }
                    continue;
                }
                if st.finished == st.total {
                    return;
                }
                st = cvar.wait(st).expect("scheduler condvar poisoned");
            }
        };

        let result = action(&dep_outputs);

        let mut st = lock.lock().expect("scheduler mutex poisoned");
        st.active -= 1;
        match result {
            Ok(val) => {
                st.succeeded_outputs.insert(task_id.clone(), val.clone());
                st.outcomes
                    .insert(task_id.clone(), TaskOutcome::Succeeded(val));
                st.events.push(TaskEvent::Succeeded(task_id.clone()));
            }
            Err(err) => {
                st.outcomes
                    .insert(task_id.clone(), TaskOutcome::Failed(err.clone()));
                st.events.push(TaskEvent::Failed(task_id.clone(), err));
            }
        }
        st.finished += 1;
        st.propagate_dependents(&task_id);
        cvar.notify_all();
    }
}

/// Builds a canonical package manifest string from succeeded dependency outputs.
///
/// Entries are ordered by [`TaskId`] so the manifest is identical regardless of the
/// order in which upstream preparation tasks finished.
pub fn build_manifest(inputs: &BTreeMap<TaskId, String>) -> String {
    inputs
        .iter()
        .map(|(id, val)| format!("{}={val}", id.as_str()))
        .collect::<Vec<_>>()
        .join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Barrier;
    use std::time::Duration;

    fn asset_dag(fonts_delay_ms: u64, icons_delay_ms: u64, fail_icons: bool) -> TaskDag<String> {
        let mut dag = TaskDag::new();
        dag.add_task("fonts", Vec::<&str>::new(), move |_| {
            if fonts_delay_ms > 0 {
                thread::sleep(Duration::from_millis(fonts_delay_ms));
            }
            Ok("font-pack-v1".to_string())
        })
        .unwrap();

        dag.add_task("icons", Vec::<&str>::new(), move |_| {
            if icons_delay_ms > 0 {
                thread::sleep(Duration::from_millis(icons_delay_ms));
            }
            if fail_icons {
                Err("icon atlas missing".to_string())
            } else {
                Ok("icon-pack-v1".to_string())
            }
        })
        .unwrap();

        dag.add_task("package", ["fonts", "icons"], |deps| {
            Ok(build_manifest(deps))
        })
        .unwrap();

        dag
    }

    #[test]
    fn different_completion_orders_produce_identical_manifest() {
        let r1 = asset_dag(25, 5, false).execute(2).unwrap();
        let r2 = asset_dag(5, 25, false).execute(2).unwrap();

        assert!(r1.all_succeeded());
        assert!(r2.all_succeeded());

        let m1 = r1.output(&TaskId::new("package")).unwrap();
        let m2 = r2.output(&TaskId::new("package")).unwrap();
        assert_eq!(m1, "fonts=font-pack-v1\nicons=icon-pack-v1");
        assert_eq!(m1, m2);

        // Verify package always started after both fonts and icons succeeded.
        for report in [&r1, &r2] {
            let pkg_start = report
                .events
                .iter()
                .position(|e| matches!(e, TaskEvent::Started(id) if id.as_str() == "package"))
                .unwrap();
            let fonts_done = report
                .events
                .iter()
                .position(|e| matches!(e, TaskEvent::Succeeded(id) if id.as_str() == "fonts"))
                .unwrap();
            let icons_done = report
                .events
                .iter()
                .position(|e| matches!(e, TaskEvent::Succeeded(id) if id.as_str() == "icons"))
                .unwrap();
            assert!(fonts_done < pkg_start);
            assert!(icons_done < pkg_start);
        }
    }

    #[test]
    fn failure_skips_package_while_independent_tasks_complete() {
        let mut dag = asset_dag(10, 0, true);
        dag.add_task("lint_metadata", Vec::<&str>::new(), |_| {
            Ok("metadata-ok".to_string())
        })
        .unwrap();

        let report = dag.execute(2).unwrap();
        assert!(!report.all_succeeded());

        assert_eq!(
            report.outcomes.get(&TaskId::new("fonts")),
            Some(&TaskOutcome::Succeeded("font-pack-v1".to_string()))
        );
        assert_eq!(
            report.outcomes.get(&TaskId::new("lint_metadata")),
            Some(&TaskOutcome::Succeeded("metadata-ok".to_string()))
        );
        assert_eq!(
            report.outcomes.get(&TaskId::new("icons")),
            Some(&TaskOutcome::Failed("icon atlas missing".to_string()))
        );
        assert_eq!(
            report.outcomes.get(&TaskId::new("package")),
            Some(&TaskOutcome::Skipped {
                failed_deps: vec![TaskId::new("icons")],
            })
        );
    }

    #[test]
    fn single_worker_completes_without_deadlock() {
        let report = asset_dag(0, 0, false).execute(1).unwrap();
        assert!(report.all_succeeded());
        assert_eq!(report.max_concurrency_observed, 1);
        assert_eq!(
            report.output(&TaskId::new("package")).map(String::as_str),
            Some("fonts=font-pack-v1\nicons=icon-pack-v1")
        );
    }

    #[test]
    fn bounded_workers_parallelize_independent_tasks() {
        let barrier = Arc::new(Barrier::new(2));
        let mut dag = TaskDag::new();

        let b1 = Arc::clone(&barrier);
        dag.add_task("a", Vec::<&str>::new(), move |_| {
            b1.wait();
            Ok("a".to_string())
        })
        .unwrap();

        let b2 = Arc::clone(&barrier);
        dag.add_task("b", Vec::<&str>::new(), move |_| {
            b2.wait();
            Ok("b".to_string())
        })
        .unwrap();

        let report = dag.execute(2).unwrap();
        assert!(report.all_succeeded());
        assert_eq!(report.max_concurrency_observed, 2);
    }

    #[test]
    fn detects_missing_dependency_and_cycle() {
        let mut missing = TaskDag::<String>::new();
        missing
            .add_task("package", ["fonts"], |_| Ok("ok".to_string()))
            .unwrap();
        assert_eq!(
            missing.validate(),
            Err(TaskDagError::MissingDependency {
                task: TaskId::new("package"),
                dependency: TaskId::new("fonts"),
            })
        );

        let mut cycle = TaskDag::<String>::new();
        cycle
            .add_task("a", ["b"], |_| Ok("a".to_string()))
            .unwrap();
        cycle
            .add_task("b", ["a"], |_| Ok("b".to_string()))
            .unwrap();
        assert_eq!(cycle.validate(), Err(TaskDagError::Cycle));
    }
}
