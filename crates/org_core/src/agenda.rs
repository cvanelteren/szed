use std::path::PathBuf;

use chrono::{Duration, NaiveDate};
use serde::{Deserialize, Serialize};

use crate::vault::VaultIndex;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum AgendaScope {
    Today,
    Week,
    Upcoming,
    Overdue,
    AllTodos,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgendaQuery {
    pub scope: AgendaScope,
    pub today: NaiveDate,
    pub tag_filter: Option<String>,
    pub state_filter: Option<String>,
    pub include_done: bool,
}

impl AgendaQuery {
    pub fn new(scope: AgendaScope, today: NaiveDate) -> Self {
        Self {
            scope,
            today,
            tag_filter: None,
            state_filter: None,
            include_done: false,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgendaItem {
    pub path: PathBuf,
    pub doc_title: String,
    pub line: usize,
    pub heading_title: String,
    pub todo_state: Option<String>,
    pub todo_is_done: bool,
    pub priority: Option<char>,
    pub tags: Vec<String>,
    pub scheduled: Option<NaiveDate>,
    pub deadline: Option<NaiveDate>,
    pub active_date: Option<NaiveDate>,
    pub effective_date: Option<NaiveDate>,
    pub is_overdue: bool,
    pub days_until: Option<i64>,
}

pub fn query_agenda(vault: &VaultIndex, query: &AgendaQuery) -> Vec<AgendaItem> {
    let mut items = Vec::new();
    let week_end = query.today + Duration::days(7);
    let upcoming_end = query.today + Duration::days(30);

    for doc in vault.documents() {
        for heading in &doc.headings {
            if !query.include_done && heading.todo_is_done {
                continue;
            }
            if let Some(tag_filter) = &query.tag_filter
                && !heading
                    .inherited_tags
                    .iter()
                    .any(|tag| tag.eq_ignore_ascii_case(tag_filter))
            {
                continue;
            }
            if let Some(state_filter) = &query.state_filter
                && heading
                    .todo_state
                    .as_deref()
                    .is_none_or(|state| !state.eq_ignore_ascii_case(state_filter))
            {
                continue;
            }

            let scheduled = heading.scheduled.as_ref().map(|ts| ts.date);
            let deadline = heading.deadline.as_ref().map(|ts| ts.date);
            let active_date = heading
                .timestamps
                .iter()
                .filter(|ts| ts.active)
                .map(|ts| ts.date)
                .min();

            let effective_date = match (deadline, scheduled, active_date) {
                (Some(d), Some(s), _) => Some(d.min(s)),
                (Some(d), None, _) => Some(d),
                (None, Some(s), _) => Some(s),
                (None, None, Some(a)) => Some(a),
                (None, None, None) => None,
            };

            let is_overdue = !heading.todo_is_done
                && effective_date.is_some_and(|date| date < query.today);

            let matches_scope = match query.scope {
                AgendaScope::Today => {
                    is_overdue
                        || scheduled.is_some_and(|d| d <= query.today)
                        || deadline.is_some_and(|d| d <= query.today)
                        || active_date.is_some_and(|d| d == query.today)
                }
                AgendaScope::Week => {
                    is_overdue
                        || effective_date
                            .is_some_and(|date| date >= query.today && date <= week_end)
                }
                AgendaScope::Upcoming => effective_date
                    .is_some_and(|date| date >= query.today && date <= upcoming_end),
                AgendaScope::Overdue => is_overdue,
                AgendaScope::AllTodos => heading.todo_state.is_some(),
            };

            if !matches_scope {
                continue;
            }

            let days_until = effective_date.map(|date| (date - query.today).num_days());

            items.push(AgendaItem {
                path: doc.path.clone(),
                doc_title: doc.title.clone(),
                line: heading.line,
                heading_title: heading.title.clone(),
                todo_state: heading.todo_state.clone(),
                todo_is_done: heading.todo_is_done,
                priority: heading.priority,
                tags: heading.inherited_tags.clone(),
                scheduled,
                deadline,
                active_date,
                effective_date,
                is_overdue,
                days_until,
            });
        }
    }

    items.sort_by(|left, right| {
        right
            .is_overdue
            .cmp(&left.is_overdue)
            .then_with(|| match (left.effective_date, right.effective_date) {
                (Some(a), Some(b)) => a.cmp(&b),
                (Some(_), None) => std::cmp::Ordering::Less,
                (None, Some(_)) => std::cmp::Ordering::Greater,
                (None, None) => std::cmp::Ordering::Equal,
            })
            .then_with(|| {
                let left_prio = left.priority.unwrap_or('Z');
                let right_prio = right.priority.unwrap_or('Z');
                left_prio.cmp(&right_prio)
            })
            .then_with(|| left.heading_title.cmp(&right.heading_title))
    });

    items
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn queries_today_overdue_and_all_todos() {
        let mut vault = VaultIndex::new(PathBuf::from("/vault"));
        vault.upsert_document(
            PathBuf::from("/vault/work.org"),
            r#"#+TITLE: Work
* TODO [#A] Submit paper :research:
DEADLINE: <2026-12-22 Tue>
* TODO [#B] Review PR :code:
SCHEDULED: <2026-12-24 Thu>
* NEXT Backlog task
* DONE Finished item
SCHEDULED: <2026-12-24 Thu>
"#,
        );

        let today = NaiveDate::from_ymd_opt(2026, 12, 24).unwrap();
        let today_items = query_agenda(&vault, &AgendaQuery::new(AgendaScope::Today, today));
        assert_eq!(today_items.len(), 2);
        assert_eq!(today_items[0].heading_title, "Submit paper");
        assert!(today_items[0].is_overdue);
        assert_eq!(today_items[1].heading_title, "Review PR");

        let all_todos = query_agenda(&vault, &AgendaQuery::new(AgendaScope::AllTodos, today));
        assert_eq!(all_todos.len(), 3);
    }
}
