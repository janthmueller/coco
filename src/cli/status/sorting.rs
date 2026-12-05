use std::cmp::Ordering;
use std::collections::HashMap;
use std::str::FromStr;

use anyhow::{Result, ensure};
use clap::ValueEnum;

use crate::protocol::{WorkspaceListItem, WorkspaceUsageItem};

use super::HomeStatusRow;

mod value;
use value::SortValue;
#[cfg(test)]
pub(super) use value::state_order;

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub(in crate::cli) enum SortField {
    State,
    #[value(alias = "workspace")]
    Name,
    #[value(alias = "repository")]
    Repo,
    Model,
    Branch,
    Recent,
    Memory,
    Cpu,
    Procs,
    Tokens,
    Context,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::cli) struct SortKey {
    pub(in crate::cli) field: SortField,
    descending: bool,
}

impl FromStr for SortKey {
    type Err = String;

    fn from_str(value: &str) -> std::result::Result<Self, Self::Err> {
        let (reverse, name) = value
            .strip_prefix('-')
            .map_or((false, value), |name| (true, name));
        let field = <SortField as ValueEnum>::from_str(name, false)?;
        Ok(Self {
            field,
            // Recent starts newest-first; '-' reverses a key's normal order.
            descending: if field == SortField::Recent {
                !reverse
            } else {
                reverse
            },
        })
    }
}

#[derive(Debug)]
pub(super) struct SortPlan {
    keys: Vec<SortKey>,
}

impl SortPlan {
    pub(super) fn new(keys: &[SortKey], resources: bool, usage: bool) -> Result<Self> {
        let mut ordered = Vec::new();
        for key in keys {
            ensure!(
                !ordered
                    .iter()
                    .any(|previous: &SortKey| previous.field == key.field),
                "each sort field may appear only once"
            );
            ensure!(
                !matches!(
                    key.field,
                    SortField::Memory | SortField::Cpu | SortField::Procs
                ) || resources,
                "resource sort keys require --resources (-r)"
            );
            ensure!(
                !matches!(key.field, SortField::Tokens | SortField::Context) || usage,
                "usage sort keys require --usage (-u)"
            );
            ordered.push(*key);
        }
        for field in [SortField::Repo, SortField::Name] {
            if !ordered.iter().any(|key| key.field == field) {
                ordered.push(SortKey {
                    field,
                    descending: false,
                });
            }
        }
        Ok(Self { keys: ordered })
    }

    pub(super) fn apply(
        &self,
        rows: &mut [WorkspaceListItem],
        usage: Option<&[WorkspaceUsageItem]>,
    ) {
        let usage = usage
            .unwrap_or_default()
            .iter()
            .map(|item| (item.workspace.id.as_str(), item))
            .collect::<HashMap<_, _>>();
        // Cache owned raw values once, not formatted strings or model labels on
        // every comparison. IDs alone are the final deterministic tie-breaker.
        let values = rows
            .iter()
            .map(|row| {
                let usage = usage.get(row.workspace.id.as_str()).copied();
                (row.workspace.id.clone(), self.values(row, usage))
            })
            .collect::<HashMap<_, _>>();
        rows.sort_by(|left, right| {
            let left_values = &values[&left.workspace.id];
            let right_values = &values[&right.workspace.id];
            self.compare_values(left_values, right_values)
                .then_with(|| left.workspace.id.cmp(&right.workspace.id))
        });
    }

    pub(super) fn apply_home_rows<'a>(
        &self,
        rows: Vec<HomeStatusRow<'a>>,
    ) -> Vec<HomeStatusRow<'a>> {
        let mut ranked = rows
            .into_iter()
            .map(|row| {
                let values = self.values(row.item, row.usage);
                (row, values)
            })
            .collect::<Vec<_>>();
        ranked.sort_by(|(left, left_values), (right, right_values)| {
            self.compare_values(left_values, right_values)
                .then_with(|| left.home.cmp(right.home))
                .then_with(|| left.item.workspace.id.cmp(&right.item.workspace.id))
        });
        ranked.into_iter().map(|(row, _)| row).collect()
    }

    fn values(
        &self,
        row: &WorkspaceListItem,
        usage: Option<&WorkspaceUsageItem>,
    ) -> Vec<Option<SortValue>> {
        self.keys
            .iter()
            .map(|key| value::read(row, key.field, usage))
            .collect()
    }

    fn compare_values(&self, left: &[Option<SortValue>], right: &[Option<SortValue>]) -> Ordering {
        self.keys
            .iter()
            .zip(left.iter().zip(right))
            .map(|(key, (left, right))| compare(left.as_ref(), right.as_ref(), key.descending))
            .find(|order| *order != Ordering::Equal)
            .unwrap_or(Ordering::Equal)
    }
}

fn compare(left: Option<&SortValue>, right: Option<&SortValue>, descending: bool) -> Ordering {
    match (left, right) {
        (None, None) => Ordering::Equal,
        (None, Some(_)) => Ordering::Greater,
        (Some(_), None) => Ordering::Less,
        (Some(left), Some(right)) if descending => right.compare(left),
        (Some(left), Some(right)) => left.compare(right),
    }
}

pub(in crate::cli) fn sort_workspace_collection(rows: &mut [WorkspaceListItem]) {
    SortPlan::new(&[], false, false)
        .expect("default sort is valid")
        .apply(rows, None);
}
