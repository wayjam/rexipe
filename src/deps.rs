use crate::model::ir::ResolvedPlugin;
use crate::model::source::PluginId;
use std::collections::{BTreeMap, BTreeSet};
use thiserror::Error;

#[derive(Debug, Error, PartialEq, Eq)]
pub enum DepsError {
    #[error("plugin '{plugin}' depends on missing plugin '{dependency}'")]
    MissingDependency {
        plugin: PluginId,
        dependency: PluginId,
    },

    #[error("plugin '{plugin}' depends on disabled or skipped plugin '{dependency}'")]
    DisabledDependency {
        plugin: PluginId,
        dependency: PluginId,
    },

    #[error("dependency cycle detected: {}", format_cycle(.cycle))]
    CycleDetected { cycle: Vec<PluginId> },
}

fn format_cycle(cycle: &[PluginId]) -> String {
    cycle
        .iter()
        .map(PluginId::as_str)
        .collect::<Vec<_>>()
        .join(" -> ")
}

pub fn sort_resolved_plugins(
    plugins: Vec<ResolvedPlugin>,
    skipped_or_disabled: &BTreeSet<PluginId>,
) -> Result<Vec<ResolvedPlugin>, DepsError> {
    let mut by_id: BTreeMap<PluginId, ResolvedPlugin> = BTreeMap::new();
    for p in plugins {
        by_id.insert(p.id.clone(), p);
    }

    let mut in_degree: BTreeMap<PluginId, usize> = BTreeMap::new();
    let mut dependents: BTreeMap<PluginId, Vec<PluginId>> = BTreeMap::new();

    for id in by_id.keys() {
        in_degree.insert(id.clone(), 0);
        dependents.insert(id.clone(), Vec::new());
    }

    for (id, plugin) in &by_id {
        let present = plugin.optional.iter().filter(|dep| by_id.contains_key(*dep));
        for dep in plugin.deps.iter().chain(present) {
            if dep == id {
                return Err(DepsError::CycleDetected {
                    cycle: vec![id.clone(), id.clone()],
                });
            }
            if !by_id.contains_key(dep) {
                if skipped_or_disabled.contains(dep) {
                    return Err(DepsError::DisabledDependency {
                        plugin: id.clone(),
                        dependency: dep.clone(),
                    });
                }
                return Err(DepsError::MissingDependency {
                    plugin: id.clone(),
                    dependency: dep.clone(),
                });
            }
            if let Some(deg) = in_degree.get_mut(id) {
                *deg += 1;
            }
            if let Some(list) = dependents.get_mut(dep) {
                list.push(id.clone());
            }
        }
    }

    let mut ready: BTreeSet<PluginId> = in_degree
        .iter()
        .filter_map(|(id, &deg)| if deg == 0 { Some(id.clone()) } else { None })
        .collect();

    let mut order: Vec<PluginId> = Vec::with_capacity(by_id.len());

    while let Some(next) = ready.pop_first() {
        order.push(next.clone());
        if let Some(children) = dependents.get(&next) {
            for child in children {
                if let Some(deg) = in_degree.get_mut(child) {
                    *deg -= 1;
                    if *deg == 0 {
                        ready.insert(child.clone());
                    }
                }
            }
        }
    }

    if order.len() < by_id.len() {
        let remaining: BTreeSet<PluginId> = by_id
            .keys()
            .filter(|id| in_degree.get(*id).copied().unwrap_or(0) > 0)
            .cloned()
            .collect();
        let cycle = find_cycle(&remaining, &by_id);
        return Err(DepsError::CycleDetected { cycle });
    }

    let mut result = Vec::with_capacity(order.len());
    for id in order {
        if let Some(plugin) = by_id.remove(&id) {
            result.push(plugin);
        }
    }
    Ok(result)
}

fn find_cycle(
    remaining: &BTreeSet<PluginId>,
    by_id: &BTreeMap<PluginId, ResolvedPlugin>,
) -> Vec<PluginId> {
    let mut visited: BTreeSet<PluginId> = BTreeSet::new();
    let mut stack: Vec<PluginId> = Vec::new();
    let mut on_stack: BTreeSet<PluginId> = BTreeSet::new();

    for start in remaining {
        if visited.contains(start) {
            continue;
        }
        if let Some(cycle) = dfs_cycle(start, remaining, by_id, &mut visited, &mut stack, &mut on_stack) {
            return cycle;
        }
    }

    remaining.iter().cloned().collect()
}

fn dfs_cycle(
    node: &PluginId,
    remaining: &BTreeSet<PluginId>,
    by_id: &BTreeMap<PluginId, ResolvedPlugin>,
    visited: &mut BTreeSet<PluginId>,
    stack: &mut Vec<PluginId>,
    on_stack: &mut BTreeSet<PluginId>,
) -> Option<Vec<PluginId>> {
    visited.insert(node.clone());
    stack.push(node.clone());
    on_stack.insert(node.clone());

    if let Some(plugin) = by_id.get(node) {
        for dep in plugin.deps.iter().chain(&plugin.optional) {
            if !remaining.contains(dep) {
                continue;
            }
            if on_stack.contains(dep) {
                if let Some(pos) = stack.iter().position(|x| x == dep) {
                    let mut cycle = stack[pos..].to_vec();
                    cycle.push(dep.clone());
                    return Some(cycle);
                }
            } else if !visited.contains(dep) {
                if let Some(cycle) = dfs_cycle(dep, remaining, by_id, visited, stack, on_stack) {
                    return Some(cycle);
                }
            }
        }
    }

    stack.pop();
    on_stack.remove(node);
    None
}
