use chrono::{DateTime, TimeDelta, Utc};
use serde::{Deserialize, Serialize};

pub const MAX_GAP: TimeDelta = TimeDelta::minutes(2);

#[derive(Default, Serialize, Deserialize)]
pub struct Coverage {
    pub spans: Vec<(DateTime<Utc>, DateTime<Utc>)>,
    first_session: Option<uuid::Uuid>,
    last_session: Option<uuid::Uuid>,
    has_break: bool,
}

impl Coverage {
    pub fn observe(&mut self, at: DateTime<Utc>, session: uuid::Uuid) {
        if self.last_session == Some(session)
            && let Some((_, end)) = self.spans.last_mut()
            && at - *end <= MAX_GAP
        {
            *end = at;
        } else {
            if self.spans.is_empty() && !self.has_break {
                self.first_session = Some(session);
            }
            self.spans.push((at, at));
        }
        self.last_session = Some(session);
    }

    pub fn break_span(&mut self) {
        self.has_break = true;
        self.last_session = None;
    }

    /// Only the spans touching a segment boundary can join across it.
    pub fn extend(&mut self, next: Self) {
        let mut spans = next.spans.into_iter();
        let Some((first, last)) = spans.next() else {
            if next.has_break {
                self.break_span();
            }
            return;
        };
        if self.spans.is_empty() && !self.has_break {
            self.first_session = next.first_session;
        }
        if self.last_session.is_some()
            && self.last_session == next.first_session
            && let Some((_, end)) = self.spans.last_mut()
            && first - *end <= MAX_GAP
        {
            *end = last;
        } else {
            self.spans.push((first, last));
        }
        self.spans.extend(spans);
        self.last_session = next.last_session;
        self.has_break |= next.has_break;
    }

    pub fn intersect(&mut self, other: &Self) {
        let mut overlap = Vec::new();
        let mut remaining = other.spans.iter().peekable();
        for &(first, last) in &self.spans {
            while let Some(&&(a, b)) = remaining.peek() {
                if a > last {
                    break;
                }
                if b >= first {
                    overlap.push((first.max(a), last.min(b)));
                }
                if b > last {
                    break;
                }
                remaining.next();
            }
        }
        *self = Self {
            spans: overlap,
            ..Self::default()
        };
    }

    pub fn report(&self) -> serde_json::Value {
        let longest = self.spans.iter().max_by_key(|(a, b)| *b - *a);
        let gaps: Vec<_> = self
            .spans
            .windows(2)
            .map(|pair| {
                let from = pair[0].1;
                let to = pair[1].0;
                serde_json::json!({"from": from, "to": to, "seconds": (to - from).num_seconds()})
            })
            .collect();
        serde_json::json!({
            "longest": longest,
            "longest_seconds": longest.map(|(a, b)| (*b - *a).num_seconds()),
            "gaps": gaps,
        })
    }
}
