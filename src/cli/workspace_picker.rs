use std::cmp::Ordering;
use std::path::Path;

use crate::domain::{WorkspacePhase, WorktreeMode};
use crate::protocol::{GitTracking, WorkspaceListItem};

use super::args::WorkspaceSort;
use super::output::phase_label;
use super::prompt::Choice;
use super::status::natural_cmp;
use super::style::{StyledText, Tone};

pub(super) fn choices(
    rows: &mut [WorkspaceListItem],
    sort: WorkspaceSort,
    global: bool,
    now_ms: i64,
) -> Vec<Choice> {
    rows.sort_by(|left, right| compare(key(left), key(right), sort));
    rows.iter().map(|row| choice(row, global, now_ms)).collect()
}

pub(super) struct SortKey<'a> {
    pub name: &'a str,
    pub repository_path: &'a Path,
    pub id: &'a str,
    pub recency_at_ms: Option<i64>,
}

pub(super) fn compare(left: SortKey<'_>, right: SortKey<'_>, sort: WorkspaceSort) -> Ordering {
    let order = match sort {
        WorkspaceSort::Recent => {
            valid_time(right.recency_at_ms).cmp(&valid_time(left.recency_at_ms))
        }
        WorkspaceSort::Name => Ordering::Equal,
    };
    order
        .then_with(|| natural_cmp(left.name, right.name))
        .then_with(|| left.repository_path.cmp(right.repository_path))
        .then_with(|| left.id.cmp(right.id))
}

fn key(row: &WorkspaceListItem) -> SortKey<'_> {
    SortKey {
        name: &row.workspace.name,
        repository_path: &row.repository.root_path,
        id: &row.workspace.id,
        recency_at_ms: recency(row),
    }
}

fn recency(row: &WorkspaceListItem) -> Option<i64> {
    valid_time(row.workspace.thread_runtime.as_ref()?.recency_at_ms)
}

fn valid_time(time: Option<i64>) -> Option<i64> {
    time.filter(|millis| *millis >= 0)
        .filter(|millis| chrono::DateTime::from_timestamp_millis(*millis).is_some())
}

fn choice(row: &WorkspaceListItem, global: bool, now_ms: i64) -> Choice {
    let location = global.then(|| row.repository.root_path.display().to_string());
    Row {
        name: &row.workspace.name,
        location: location.as_deref(),
        phase: Some(row.workspace.phase),
        branch: row.workspace.branch_name.as_deref(),
        detached: row.workspace.worktree_mode == WorktreeMode::Detached,
        tracking: row.git_tracking.as_ref(),
        recency_at_ms: recency(row),
    }
    .choice(now_ms)
}

pub(super) struct Row<'a> {
    pub name: &'a str,
    pub location: Option<&'a str>,
    pub phase: Option<WorkspacePhase>,
    pub branch: Option<&'a str>,
    pub detached: bool,
    pub tracking: Option<&'a GitTracking>,
    pub recency_at_ms: Option<i64>,
}

impl Row<'_> {
    pub(super) fn choice(self, now_ms: i64) -> Choice {
        let branch = match self.branch {
            Some(branch) if branch != self.name => Some(branch),
            None if self.detached => Some("detached"),
            _ => None,
        };
        // Location disambiguates the target, so it should survive truncation
        // before optional state and Git details.
        let mut detail = StyledText::new(
            [
                self.location,
                self.phase.map(|p| phase_label(p.as_str())),
                branch,
            ]
            .into_iter()
            .flatten()
            .collect::<Vec<_>>()
            .join(" · "),
            Tone::Dim,
        );
        super::git_tracking::append_badge(&mut detail, self.tracking, self.branch, false);
        Choice::new(self.name, None)
            .with_styled_detail(detail)
            .with_trailing_detail(recency_label(self.recency_at_ms, now_ms))
    }
}

fn recency_label(time: Option<i64>, now_ms: i64) -> Option<String> {
    valid_time(time).map(|time| relative_time(time, now_ms))
}

fn relative_time(time_ms: i64, now_ms: i64) -> String {
    let minutes = now_ms.saturating_sub(time_ms).max(0) / 60_000;
    match minutes {
        0 => "just now".to_owned(),
        1..60 => format!("{minutes}m ago"),
        60..1_440 => format!("{}h ago", minutes / 60),
        1_440..10_080 => format!("{}d ago", minutes / 1_440),
        10_080..40_320 => format!("{}w ago", minutes / 10_080),
        40_320..525_600 => format!("{}mo ago", (minutes / 43_200).max(1)),
        _ => format!("{}y ago", minutes / 525_600),
    }
}

#[cfg(test)]
mod tests;
