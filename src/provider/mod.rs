pub mod acp;
pub mod agy;
pub mod claude;
pub mod codex;
mod persistent;
pub use persistent::{Pool, Runtime, DEFAULT_AGENT_IDLE_SECS, MAX_AGENT_IDLE_SECS};

use crate::model::{Member, PermissionMode, ProviderKind, Room, StreamEvent};
use tokio::sync::{mpsc, oneshot};

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct TurnRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runtime: Option<Runtime>,
    pub alias: String,
    pub provider: ProviderKind,
    pub cwd: String,
    pub prompt: String,
    pub session_id: Option<String>,
    pub permission: PermissionMode,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub acp_command: Option<Vec<String>>,
}

#[derive(Debug, Clone, Copy)]
pub enum PromptContext {
    Normal,
    Blind { topic: usize, round: usize, total: usize },
    Discuss { round: usize, total: usize },
    Exec { permission: PermissionMode },
    Handoff,
}

pub fn build_incremental_prompt(
    room: &Room,
    member: &Member,
    ctx: PromptContext,
) -> Option<(String, Vec<usize>)> {
    let mut unread = room.unread_for(member);
    if let PromptContext::Blind { topic, .. } = ctx {
        // Do not feed earlier unread opinions to just some participants.
        unread.retain(|m| m.seq >= topic);
    }
    if unread.is_empty() {
        return None;
    }

    let seqs: Vec<usize> = unread.iter().map(|m| m.seq).collect();
    let mut parts = Vec::new();
    let eff_perm = match ctx {
        PromptContext::Blind { .. } => PermissionMode::ReadOnly,
        PromptContext::Exec { permission } => permission,
        _ => room.effective_permission(member),
    };

    if !member.introduced {
        let cwd = member.worker.as_ref().map_or(&room.cwd, |w| &w.cwd);
        let name = room.agent_name(&member.alias, room.next_seq);
        let peers: Vec<String> = room
            .members
            .iter()
            .filter(|m| m.alias != member.alias)
            .map(|m| room.agent_name(&m.alias, room.next_seq))
            .collect();
        let peer_desc = if peers.is_empty() {
            "the user".to_string()
        } else {
            format!("the user and {}", peers.join(", "))
        };
        let mode_note = match eff_perm {
            PermissionMode::ReadOnly => {
                "Read-only discussion mode (do not modify files; focus on analysis and discussion)."
            }
            PermissionMode::Workspace => {
                "Workspace execution mode (you may edit files and run commands within the workspace)."
            }
            PermissionMode::Auto | PermissionMode::Yolo => {
                "Execution mode (you have full permission to edit files and execute commands)."
            }
        };
        if member.attached_existing {
            parts.push(format!(
                "[Joining a collaborative discussion in {} as '{}' alongside {}. {} Your prior context in this session is preserved.]",
                cwd, name, peer_desc, mode_note
            ));
        } else {
            parts.push(format!(
                "[Collaborative discussion in {} as '{}' alongside {}. {} Respond concisely and directly.]",
                cwd, name, peer_desc, mode_note
            ));
        }
    }

    for msg in &unread {
        parts.push(format!("[{}]: {}", room.prompt_sender(msg), msg.text.trim()));
    }

    match ctx {
        PromptContext::Normal => {}
        PromptContext::Blind { round: 1, total, .. } => parts.push(format!(
            "[Blind round 1/{total}, read-only] Answer independently. Give your reasoning, assumptions and uncertainty. Do not consult other participants, their sessions or room logs. Do not modify files."
        )),
        PromptContext::Blind { round, total, .. } => parts.push(format!(
            "[Blind review {round}/{total}, read-only] Compare the previous answers to your own. Test the strongest disagreement against evidence, identify remaining uncertainties and state any revision to your answer. Do not modify files."
        )),
        PromptContext::Discuss { round, total } => {
            let has_peer_reply = room
                .messages
                .iter()
                .any(|m| !m.is_error && m.provider.is_some() && m.sender != member.alias);
            if !has_peer_reply {
                parts.push(
                    "[Discussion round]: Present your concise initial take on the topic above so the other participant(s) can review and respond."
                        .to_string(),
                );
            } else if total > 1 {
                parts.push(format!(
                    "[Autonomous discussion round {round}/{total}]: Read the latest message(s) above and respond directly to the other participant(s) — highlight agreements, disagreements, blind spots, or concrete refinements. Keep it concise. If you fully agree and have no new substantive points to add, end your reply with [CONVERGED]."
                ));
            } else {
                parts.push(
                    "[Discussion round]: Review the latest response(s) from the other participant(s) above. Briefly highlight agreements, disagreements, or missed edge cases."
                        .to_string(),
                );
            }
        }
        PromptContext::Exec { permission } => {
            parts.push(format!(
                "[Execution handoff — mode: {}]: You are now the sole executor for this task based on the discussion above. Perform the requested edits/commands directly, verify results, and summarize the changed files and outcomes clearly so the user and other participants can review.",
                permission.as_str()
            ));
        }
        PromptContext::Handoff => {
            parts.push(
                "[Interactive handoff from collaborative discussion]: Review the discussion above and proceed interactively with the user."
                    .to_string(),
            );
        }
    }

    Some((parts.join("\n\n"), seqs))
}

/// A CLI can fail after streaming text, or close stdout before it exits.
/// Keep cancellation available until the process and stderr reader finish.
async fn wait_for_exit(
    provider: ProviderKind,
    child: &mut tokio::process::Child,
    stderr: tokio::task::JoinHandle<String>,
    cancel_rx: &mut oneshot::Receiver<()>,
) -> Option<String> {
    tokio::select! {
        _ = cancel_rx => {
            let _ = child.kill().await;
            Some("cancelled by user".into())
        }
        (status, stderr) = async { (child.wait().await, stderr.await.unwrap_or_default()) } => {
            match status {
                Ok(st) if st.success() => None,
                Ok(st) => {
                    let detail = stderr.lines().rev().find(|l| !l.trim().is_empty())
                        .unwrap_or("non-zero exit");
                    Some(format!("{provider} exited ({st}): {detail}"))
                }
                Err(e) => Some(format!("failed to wait for {provider}: {e}")),
            }
        }
    }
}

pub async fn execute_turn(
    req: TurnRequest,
    tx: mpsc::UnboundedSender<StreamEvent>,
    cancel_rx: oneshot::Receiver<()>,
) {
    match req.provider {
        ProviderKind::Codex => codex::run(req, tx, cancel_rx).await,
        ProviderKind::Agy => agy::run(req, tx, cancel_rx).await,
        ProviderKind::Claude => claude::run(req, tx, cancel_rx).await,
        ProviderKind::Acp => acp::run(req, tx, cancel_rx).await,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::MessageTarget;

    #[test]
    fn labels_continue_past_z_and_never_use_model_names() {
        let members = (0..28)
            .map(|n| Member::new(format!("reviewer-{n}"), ProviderKind::Codex))
            .collect();
        let room = Room::new("/tmp".into(), members, PermissionMode::ReadOnly);
        assert_eq!(room.agent_name("reviewer-25", 1), "Agent-Z");
        assert_eq!(room.agent_name("reviewer-26", 1), "Agent-AA");
        assert_eq!(room.agent_name("reviewer-27", 1), "Agent-AB");
        assert_eq!(room.agent_name("unknown", 1), "Agent");
    }

    #[test]
    fn incremental_sync_handles_parallel_turns_without_missing_peer_replies() {
        let mut room = Room::new(
            "/tmp/proj".into(),
            vec![
                Member::new("codex".into(), ProviderKind::Codex),
                Member::new("agy".into(), ProviderKind::Agy),
            ],
            PermissionMode::ReadOnly,
        );

        let s1 = room.push_message(
            "You".into(),
            None,
            "Compare A and B".into(),
            vec![],
            MessageTarget::All,
            false,
        );

        let (_, c_seqs) =
            build_incremental_prompt(&room, &room.members[0], PromptContext::Normal).unwrap();
        let (_, a_seqs) =
            build_incremental_prompt(&room, &room.members[1], PromptContext::Normal).unwrap();
        assert_eq!(c_seqs, vec![s1]);
        assert_eq!(a_seqs, vec![s1]);

        let s2 = room.push_message(
            "codex".into(),
            Some(ProviderKind::Codex),
            "I prefer A".into(),
            vec![],
            MessageTarget::All,
            false,
        );
        room.member_mut("codex").unwrap().seen_seqs.extend(c_seqs);
        room.member_mut("codex").unwrap().seen_seqs.insert(s2);
        room.member_mut("codex").unwrap().introduced = true;

        let s3 = room.push_message(
            "agy".into(),
            Some(ProviderKind::Agy),
            "I prefer B".into(),
            vec![],
            MessageTarget::All,
            false,
        );
        room.member_mut("agy").unwrap().seen_seqs.extend(a_seqs);
        room.member_mut("agy").unwrap().seen_seqs.insert(s3);
        room.member_mut("agy").unwrap().introduced = true;

        let (c_prompt, c_next) = build_incremental_prompt(
            &room,
            &room.members[0],
            PromptContext::Discuss { round: 1, total: 3 },
        )
        .unwrap();
        let (a_prompt, a_next) = build_incremental_prompt(
            &room,
            &room.members[1],
            PromptContext::Discuss { round: 1, total: 3 },
        )
        .unwrap();

        assert_eq!(c_next, vec![s3]);
        assert!(c_prompt.contains("[Agent-B]: I prefer B"));
        assert!(c_prompt.contains("[CONVERGED]"));
        assert!(!c_prompt.contains("[Agent-A]: I prefer A"));

        assert_eq!(a_next, vec![s2]);
        assert!(a_prompt.contains("[Agent-A]: I prefer A"));
        assert!(!a_prompt.contains("[Agent-B]: I prefer B"));
    }
}
