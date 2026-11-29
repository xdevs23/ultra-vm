use crate::keys::Key;
use std::time::{Duration, Instant};

const WINDOW: Duration = Duration::from_secs(2);

#[derive(Debug, PartialEq, Eq)]
pub enum Action {
    Forward,
    Swallow,
    Previous,
    Next,
    Literal,
}

#[derive(Default)]
pub struct Chain {
    open_until: Option<Instant>,
}

impl Chain {
    pub fn key(&mut self, key: Key, now: Instant) -> Action {
        let open = self.open_until.is_some_and(|until| now <= until);
        let action = match (open, key) {
            (false, Key::CtrlZ) => Action::Swallow,
            (false, _) => Action::Forward,
            (true, Key::Left) => Action::Previous,
            (true, Key::Right) => Action::Next,
            (true, Key::CtrlZ) => Action::Literal,
            (true, _) => Action::Forward,
        };
        self.open_until = (action != Action::Forward).then_some(now + WINDOW);
        action
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(keys: &[(f64, Key)]) -> Vec<Action> {
        let start = Instant::now();
        let mut chain = Chain::default();
        keys.iter()
            .map(|&(at, key)| chain.key(key, start + Duration::from_secs_f64(at)))
            .collect()
    }

    #[test]
    fn a_key_right_after_ctrl_z_switches() {
        assert_eq!(
            run(&[(0.0, Key::CtrlZ), (0.3, Key::Right)]),
            [Action::Swallow, Action::Next]
        );
    }

    #[test]
    fn every_handled_key_renews_the_two_seconds() {
        assert_eq!(
            run(&[
                (0.0, Key::CtrlZ),
                (2.0, Key::Right),
                (3.0, Key::Right),
                (4.0, Key::Left)
            ]),
            [
                Action::Swallow,
                Action::Next,
                Action::Next,
                Action::Previous
            ]
        );
    }

    #[test]
    fn a_key_after_more_than_two_seconds_is_the_screens() {
        assert_eq!(
            run(&[(0.0, Key::CtrlZ), (4.0, Key::Right)]),
            [Action::Swallow, Action::Forward]
        );
        assert_eq!(
            run(&[(0.0, Key::CtrlZ), (2.0, Key::Right), (6.0, Key::Right)]),
            [Action::Swallow, Action::Next, Action::Forward]
        );
    }

    #[test]
    fn a_key_without_a_handler_ends_the_chain() {
        assert_eq!(
            run(&[(0.0, Key::CtrlZ), (0.5, Key::Char('a')), (0.6, Key::Right)]),
            [Action::Swallow, Action::Forward, Action::Forward]
        );
    }

    #[test]
    fn a_second_ctrl_z_passes_one_through() {
        assert_eq!(
            run(&[(0.0, Key::CtrlZ), (0.5, Key::CtrlZ), (0.8, Key::Right)]),
            [Action::Swallow, Action::Literal, Action::Next]
        );
    }

    #[test]
    fn ctrl_z_after_an_expired_chain_opens_a_new_one() {
        assert_eq!(
            run(&[(0.0, Key::CtrlZ), (5.0, Key::CtrlZ), (5.5, Key::Left)]),
            [Action::Swallow, Action::Swallow, Action::Previous]
        );
    }
}
