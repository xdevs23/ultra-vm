use std::time::{Duration, Instant};

pub const REPEAT: Duration = Duration::from_secs(15 * 60);

struct Episode<C> {
    condition: C,
    next: Option<Instant>,
}

pub struct Episodes<C> {
    episodes: Vec<Episode<C>>,
}

impl<C: Copy + Eq> Episodes<C> {
    pub fn new(conditions: impl IntoIterator<Item = C>) -> Self {
        Episodes {
            episodes: conditions
                .into_iter()
                .map(|condition| Episode {
                    condition,
                    next: None,
                })
                .collect(),
        }
    }

    pub fn holds(&self, condition: C) -> bool {
        self.episodes
            .iter()
            .any(|episode| episode.condition == condition && episode.next.is_some())
    }

    pub fn observe(&mut self, now: Instant, holds: impl Fn(C, bool) -> bool) -> Vec<C> {
        let mut due = Vec::new();
        for episode in &mut self.episodes {
            if !holds(episode.condition, episode.next.is_some()) {
                episode.next = None;
            } else if episode.next.is_none_or(|next| now >= next) {
                episode.next = Some(now + REPEAT);
                due.push(episode.condition);
            }
        }
        due
    }
}
