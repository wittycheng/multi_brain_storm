use super::{App, AutoDiscussion, MessageTarget, PermissionMode, PromptContext};
use std::collections::HashSet;

impl App {
    pub(super) fn start_blind(&mut self, args: &str) {
        let args = args.trim();
        let mut parts = args.splitn(2, char::is_whitespace);
        let (rounds, topic) = match parts.next().and_then(|n| n.parse::<usize>().ok()) {
            Some(n) => (n, parts.next().unwrap_or_default().trim()),
            None => (2, args),
        };
        if !(1..=20).contains(&rounds) || topic.is_empty() {
            self.status_notice = Some("Usage: /blind [1..20] <topic> (default 2 rounds)".into());
            return;
        }
        if self.room.members.len() < 2 {
            self.status_notice = Some("Blind review needs at least two members.".into());
            return;
        }
        let mut sessions = HashSet::new();
        for m in &self.room.members {
            if let Some(id) = &m.session_id {
                let host = m.worker.as_ref().map(|w| &w.name);
                if !sessions.insert((host, m.provider, id)) {
                    self.status_notice =
                        Some("Blind participants must use distinct native sessions.".into());
                    return;
                }
            }
        }
        let seq = self.room.push_message(
            "You".into(),
            None,
            topic.into(),
            vec![],
            MessageTarget::Discuss,
            false,
        );
        self.room.messages.last_mut().unwrap().blind_round = Some(1);
        let _ = self.store.save(&self.room);
        self.run_blind_round(AutoDiscussion {
            blind_topic: Some(seq),
            current_round: 1,
            total_rounds: rounds,
            order: self.room.members.iter().map(|m| m.alias.clone()).collect(),
            queue: Default::default(),
            converged_in_round: 0,
        });
    }

    // Called synchronously under the room's single writer. No provider event
    // or human interjection can be processed between two prompt builds.
    fn run_blind_round(&mut self, ad: AutoDiscussion) {
        let round = ad.current_round;
        let total = ad.total_rounds;
        let topic = ad.blind_topic.expect("blind discussion");
        let phase = if round == 1 {
            "independent answers"
        } else {
            "peer review"
        };
        self.status_notice = Some(format!(
            "Blind {round}/{total} · {phase} · Esc to finish this round"
        ));
        for alias in &ad.order {
            self.spawn_member_turn(
                alias,
                MessageTarget::Discuss,
                PromptContext::Blind {
                    topic,
                    round,
                    total,
                },
                Some(PermissionMode::ReadOnly),
            );
        }
        self.auto_discussion = Some(ad);
    }

    pub(super) fn advance_blind(&mut self, mut ad: AutoDiscussion) {
        if ad.current_round < ad.total_rounds {
            ad.current_round += 1;
            self.run_blind_round(ad);
        } else {
            self.status_notice = Some(format!(
                "Blind review finished ({} rounds).",
                ad.total_rounds
            ));
        }
    }
}
