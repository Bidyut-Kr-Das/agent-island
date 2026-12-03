use std::collections::VecDeque;
use std::collections::hash_map::RandomState;
use std::hash::BuildHasher;

use crate::event::{HookEvent, TodoChange};

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum TodoStatus {
    Pending,
    InProgress,
    Completed,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Todo {
    pub id: String,
    pub subject: String,
    pub status: TodoStatus,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum WaitKind {
    Permission,
    Question,
    Other,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Status {
    Idle,
    Working,
    Waiting(WaitKind),
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Finish {
    Ok,
    Error,
}

#[derive(Debug, Clone)]
pub struct Session {
    pub id: String,
    pub parent: String,
    pub project: String,
    pub cwd: String,
    pub transcript: String,
    pub color: usize,
    pub status: Status,
    pub todos: Vec<Todo>,
    pub finished: Option<Finish>,
    pub claude_pid: Option<u32>,
    pub terminal_pid: Option<u32>,
    pub changed_at: u64,
    /// When `finished` was last set (ms): later events (idle notifications) must not restart the label.
    pub finished_at: u64,
    /// The user closed this wait's card; cleared once the session stops waiting.
    pub dismissed: bool,
}

#[derive(Debug, Clone)]
pub struct Permission {
    pub req_id: u64,
    pub session_id: String,
    pub tool: String,
    pub verb: String,
    pub detail: String,
    pub full: String,
    pub timed_out: bool,
    pub gated: bool,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct Pids {
    pub claude: Option<u32>,
    pub terminal: Option<u32>,
}

#[derive(Debug, Default)]
pub struct State {
    pub sessions: Vec<Session>,
    pub permissions: VecDeque<Permission>,
    next_req: u64,
}

/// Folder name with its first letter capitalized; the rest is unchanged.
pub fn pretty(folder: &str) -> String {
    let mut c = folder.chars();
    c.next().map_or(String::new(), |f| f.to_uppercase().chain(c).collect())
}

/// Session label as (parent, name): the last two folders of the repo root above `cwd` (or of `cwd` itself), prettified.
pub fn display_parts(cwd: &str) -> (String, String) {
    let root = std::path::Path::new(cwd).ancestors().find(|a| a.join(".git").exists()).map_or(cwd, |a| a.to_str().unwrap_or(cwd));
    let parts: Vec<&str> = root.split([char::from(92), '/']).filter(|p| !p.is_empty()).collect();
    let name = parts.last().map_or(String::new(), |n| pretty(n));
    let parent = if parts.len() >= 2 { pretty(parts[parts.len() - 2]) } else { String::new() };
    (parent, name)
}

/// A random color index in 0..6, preferring ones not in `used`.
fn pick_color(used: &[usize], seed: u64) -> usize {
    let free: Vec<usize> = (0..6).filter(|c| !used.contains(c)).collect();
    let all = [0, 1, 2, 3, 4, 5];
    let candidates = if free.is_empty() { &all[..] } else { &free[..] };
    candidates[seed as usize % candidates.len()]
}

pub(crate) fn apply_todo(todos: &mut Vec<Todo>, change: TodoChange) {
    match change {
        TodoChange::Replace(list) => *todos = list,
        TodoChange::Upsert(t) => match todos.iter_mut().find(|x| x.id == t.id) {
            Some(x) => *x = t,
            None => {
                // A new set after a finished one replaces it instead of growing the list.
                if todos.iter().all(|x| x.status == TodoStatus::Completed) {
                    todos.clear();
                }
                todos.push(t);
            }
        },
        TodoChange::Update(t) => {
            if let Some(x) = todos.iter_mut().find(|x| x.id == t.id) {
                *x = t;
            }
        }
        TodoChange::SetStatus { id, status } => {
            if let Some(x) = todos.iter_mut().find(|x| x.id == id) {
                x.status = status;
            }
        }
        TodoChange::Rename { id, subject } => {
            if let Some(x) = todos.iter_mut().find(|x| x.id == id) {
                x.subject = subject;
            }
        }
        TodoChange::Remove(id) => todos.retain(|x| x.id != id),
    }
}

/// A pid-less session silent this long (ms) is treated as gone.
const STALE_MS: u64 = 30 * 60 * 1000;

impl State {
    pub fn apply(&mut self, ev: &HookEvent, pids: Pids, now: u64) -> Option<u64> {
        let sid = ev.session_id.as_str();
        if ev.name == "SessionEnd" {
            self.sessions.retain(|s| s.id != sid);
            self.permissions.retain(|p| p.session_id != sid);
            return None;
        }
        let idx = match self.sessions.iter().position(|s| s.id == sid) {
            Some(i) => i,
            None => {
                let used: Vec<usize> = self.sessions.iter().map(|s| s.color).collect();
                let color = pick_color(&used, RandomState::new().hash_one(sid));
                let (parent, project) = display_parts(&ev.cwd);
                self.sessions.push(Session {
                    id: sid.to_owned(),
                    parent,
                    project,
                    cwd: ev.cwd.clone(),
                    transcript: ev.transcript_path.clone(),
                    color,
                    status: Status::Idle,
                    todos: Vec::new(),
                    finished: None,
                    claude_pid: None,
                    terminal_pid: None,
                    changed_at: now,
                    finished_at: 0,
                    dismissed: false,
                });
                self.sessions.len() - 1
            }
        };
        match ev.name.as_str() {
            // The turn is over: any blocking hook for this session is dead or moot.
            "Stop" | "StopFailure" | "UserPromptSubmit" => self.permissions.retain(|p| p.session_id != sid),
            // Any later event moves the session on (spec 6, "Leaving the waiting state").
            "Notification" | "PermissionRequest" => {}
            _ => self.permissions.retain(|p| p.session_id != sid || !p.timed_out),
        }
        let has_card = self.permissions.iter().any(|p| p.session_id == sid);
        let has_pending = self.permissions.iter().any(|p| p.session_id == sid && !p.timed_out);
        let s = &mut self.sessions[idx];
        s.changed_at = now;
        if s.transcript.is_empty() {
            s.transcript = ev.transcript_path.clone();
        }
        if !ev.cwd.is_empty() && ev.cwd != s.cwd {
            s.cwd = ev.cwd.clone();
            (s.parent, s.project) = display_parts(&ev.cwd);
        }
        s.claude_pid = pids.claude.or(s.claude_pid);
        s.terminal_pid = pids.terminal.or(s.terminal_pid);
        let tool = ev.tool_name.as_deref().unwrap_or_default();
        let ask = tool == "AskUserQuestion";
        let mut req_id = None;
        match ev.name.as_str() {
            "SessionStart" => s.status = Status::Idle,
            "UserPromptSubmit" => {
                s.status = Status::Working;
                s.finished = None;
            }
            "Stop" => {
                s.status = Status::Idle;
                s.finished = Some(Finish::Ok);
                s.finished_at = now;
            }
            "StopFailure" => {
                s.status = Status::Idle;
                s.finished = Some(Finish::Error);
                s.finished_at = now;
            }
            "PermissionRequest" if ask => s.status = Status::Waiting(WaitKind::Question),
            "PermissionRequest" | "PreToolUse" if ev.name == "PermissionRequest" || ev.gated => {
                self.next_req += 1;
                let mcp = ev.mcp_server.as_deref();
                let (mut verb, full) = crate::detail::full_line(tool, &ev.tool_input, mcp);
                if ev.gated {
                    verb = "Wants to run a gated command".to_owned();
                }
                let (_, detail) = crate::detail::detail_line(tool, &ev.tool_input, mcp);
                self.permissions.push_back(Permission {
                    req_id: self.next_req,
                    session_id: sid.to_owned(),
                    tool: tool.to_owned(),
                    verb,
                    detail,
                    full,
                    timed_out: false,
                    gated: ev.gated,
                });
                s.status = Status::Waiting(WaitKind::Permission);
                req_id = Some(self.next_req);
            }
            "PreToolUse" if ask => s.status = Status::Waiting(WaitKind::Question),
            "PreToolUse" => s.status = Status::Working,
            "PostToolUse" => {
                if let Some(change) = crate::event::todo_change(ev) {
                    apply_todo(&mut s.todos, change);
                }
                s.status = Status::Working;
            }
            "Notification" => match ev.notification_type.as_deref() {
                // permission_prompt duplicates the permission card
                Some("permission_prompt" | "idle_prompt" | "agent_completed") => {}
                _ if has_card || s.status == Status::Waiting(WaitKind::Question) => {}
                _ => s.status = Status::Waiting(WaitKind::Other),
            },
            _ => {
                if matches!(s.status, Status::Waiting(WaitKind::Question | WaitKind::Other)) {
                    s.status = Status::Working;
                }
            }
        }
        if has_pending && s.status != Status::Waiting(WaitKind::Question) {
            s.status = Status::Waiting(WaitKind::Permission);
        }
        if !matches!(s.status, Status::Waiting(_)) {
            s.dismissed = false;
        }
        req_id
    }

    // Leaves Waiting(Permission) once no un-timed-out card remains for the session.
    fn settle(&mut self, session_id: &str) {
        let pending = self.permissions.iter().any(|p| p.session_id == session_id && !p.timed_out);
        let any = self.permissions.iter().any(|p| p.session_id == session_id);
        if let Some(s) = self.sessions.iter_mut().find(|s| s.id == session_id)
            && s.status == Status::Waiting(WaitKind::Permission)
            && !pending
        {
            s.status = if any { Status::Waiting(WaitKind::Other) } else { Status::Working };
            s.dismissed &= any;
        }
    }

    pub fn resolve(&mut self, req_id: u64) {
        if let Some(pos) = self.permissions.iter().position(|p| p.req_id == req_id) {
            let p = self.permissions.remove(pos).unwrap();
            self.settle(&p.session_id);
        }
    }

    /// Esc in the terminal: Claude Code sends no Stop, so the island ends the turn itself. Idle, not
    /// done: nothing finished.
    pub fn interrupt(&mut self, session_id: &str) {
        self.permissions.retain(|p| p.session_id != session_id);
        if let Some(s) = self.sessions.iter_mut().find(|s| s.id == session_id) {
            s.status = Status::Idle;
            s.finished = None;
            s.dismissed = false;
        }
    }

    /// A fresh request id, for work that has no permission card (held questions).
    pub fn next_id(&mut self) -> u64 {
        self.next_req += 1;
        self.next_req
    }

    pub fn timeout(&mut self, req_id: u64) {
        if let Some(pos) = self.permissions.iter().position(|p| p.req_id == req_id) {
            // A gated command was already denied by the hook: nothing waits in the terminal.
            let p = &mut self.permissions[pos];
            p.timed_out = true;
            let sid = p.session_id.clone();
            if p.gated {
                self.permissions.remove(pos);
            }
            self.settle(&sid);
        }
    }

    pub fn set_todos(&mut self, session_id: &str, todos: Vec<Todo>) {
        if let Some(s) = self.sessions.iter_mut().find(|s| s.id == session_id) {
            s.todos = todos;
        }
    }

    pub fn mark_seen(&mut self, session_id: &str) {
        if let Some(s) = self.sessions.iter_mut().find(|s| s.id == session_id) {
            s.finished = None;
        }
    }

    /// Drops sessions with no known claude pid that have been silent for STALE_MS and are not waiting
    /// on the user (`now` in ms, like `changed_at`). Sessions with a pid leave through `exited`.
    pub fn prune(&mut self, now: u64) {
        self.sessions.retain(|s| s.claude_pid.is_some() || matches!(s.status, Status::Waiting(_)) || now.saturating_sub(s.changed_at) < STALE_MS);
        self.drop_orphan_permissions();
    }

    /// Drops the sessions whose claude process `pid` has exited.
    pub fn exited(&mut self, pid: u32) {
        self.sessions.retain(|s| s.claude_pid != Some(pid));
        self.drop_orphan_permissions();
    }

    fn drop_orphan_permissions(&mut self) {
        let sessions = &self.sessions;
        self.permissions.retain(|p| sessions.iter().any(|s| s.id == p.session_id));
    }

    pub fn is_empty(&self) -> bool {
        self.sessions.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::event::parse;
    use serde_json::{Value, json};

    const CWD: &str = r"D:\projects\payments-api";

    fn ev(name: &str, session: &str, extra: Value) -> HookEvent {
        let mut raw = json!({"hook_event_name": name, "session_id": session, "cwd": CWD, "transcript_path": "t.jsonl"});
        raw.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
        parse(&raw).unwrap()
    }

    fn go(s: &mut State, name: &str, session: &str, extra: Value) -> Option<u64> {
        s.apply(&ev(name, session, extra), Pids::default(), 1)
    }

    fn status(s: &State, id: &str) -> Status {
        s.sessions.iter().find(|x| x.id == id).unwrap().status
    }

    fn perm(s: &mut State, session: &str, tool: &str) -> u64 {
        go(s, "PermissionRequest", session, json!({"tool_name": tool})).unwrap()
    }

    #[test]
    fn session_start_adds_idle_session() {
        let mut s = State::default();
        go(&mut s, "SessionStart", "a", json!({}));
        assert_eq!(s.sessions.len(), 1);
        assert_eq!((s.sessions[0].parent.as_str(), s.sessions[0].project.as_str()), ("Projects", "Payments-api"));
        assert_eq!(s.sessions[0].status, Status::Idle);
        assert_eq!(s.sessions[0].transcript, "t.jsonl");
    }

    fn tmp(tag: &str) -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("ai-dn-{}-{tag}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        d
    }

    #[test]
    fn pretty_title_cases_words() {
        assert_eq!(pretty("os-bots-worker"), "Os-bots-worker");
        assert_eq!(pretty("openscholar_bots.v2"), "Openscholar_bots.v2");
        assert_eq!(pretty("bots"), "Bots");
        assert_eq!(pretty(""), "");
        assert_eq!(pretty("API"), "API");
    }

    fn parts(cwd: &str) -> (String, String) {
        display_parts(cwd)
    }

    fn pair(a: &str, b: &str) -> (String, String) {
        (a.to_string(), b.to_string())
    }

    #[test]
    fn display_parts_uses_repo_root() {
        let t = tmp("root");
        let app = t.join("ws/repo/app/src");
        std::fs::create_dir_all(&app).unwrap();
        std::fs::create_dir(t.join("ws/repo/.git")).unwrap();
        assert_eq!(parts(app.to_str().unwrap()), pair("Ws", "Repo"));
        std::fs::remove_dir_all(&t).unwrap();
    }

    #[test]
    fn display_parts_git_file_counts() {
        let t = tmp("file");
        let app = t.join("ws/wt/src");
        std::fs::create_dir_all(&app).unwrap();
        std::fs::write(t.join("ws/wt/.git"), "gitdir: x").unwrap();
        assert_eq!(parts(app.to_str().unwrap()), pair("Ws", "Wt"));
        std::fs::remove_dir_all(&t).unwrap();
    }

    #[test]
    fn display_parts_no_repo_uses_cwd() {
        let t = tmp("none");
        let c = t.join("a/b/c");
        std::fs::create_dir_all(&c).unwrap();
        assert_eq!(parts(c.to_str().unwrap()), pair("B", "C"));
        std::fs::remove_dir_all(&t).unwrap();
    }

    #[test]
    fn display_parts_missing_path() {
        assert_eq!(parts(r"Z:\nope\gone\deep"), pair("Gone", "Deep"));
    }

    #[test]
    fn display_parts_root_and_single() {
        assert_eq!(parts(r"D:\"), pair("", "D:"));
        assert_eq!(parts("/home"), pair("", "Home"));
        assert_eq!(parts(""), pair("", ""));
    }

    #[test]
    fn display_parts_trailing_and_forward_slashes() {
        assert_eq!(parts(r"D:\projects\x-app\"), pair("Projects", "X-app"));
        assert_eq!(parts("/home/me/y-app"), pair("Me", "Y-app"));
    }

    #[test]
    fn unknown_session_created_on_any_event() {
        let mut s = State::default();
        go(&mut s, "PreToolUse", "a", json!({"tool_name": "Bash"}));
        assert_eq!(s.sessions.len(), 1);
        assert_eq!(status(&s, "a"), Status::Working);
    }

    #[test]
    fn prompt_keeps_todos() {
        let mut s = State::default();
        go(&mut s, "PostToolUse", "a", json!({"tool_name": "TaskCreate",
            "tool_input": {"subject": "X"}, "tool_response": {"task": {"id": "1"}}}));
        go(&mut s, "Stop", "a", json!({}));
        assert_eq!(s.sessions[0].todos.len(), 1);
        assert_eq!(s.sessions[0].finished, Some(Finish::Ok));
        go(&mut s, "UserPromptSubmit", "a", json!({}));
        assert_eq!(s.sessions[0].status, Status::Working);
        assert_eq!(s.sessions[0].todos.len(), 1, "task list persists across prompts");
        assert_eq!(s.sessions[0].finished, None);
    }

    #[test]
    fn stop_sets_idle_and_finished_ok() {
        let mut s = State::default();
        go(&mut s, "UserPromptSubmit", "a", json!({}));
        go(&mut s, "Stop", "a", json!({}));
        assert_eq!(s.sessions[0].status, Status::Idle);
        assert_eq!(s.sessions[0].finished, Some(Finish::Ok));
    }

    #[test]
    fn interrupt_sets_idle_and_drops_cards() {
        let mut s = State::default();
        go(&mut s, "UserPromptSubmit", "a", json!({}));
        perm(&mut s, "a", "Bash");
        s.interrupt("a");
        assert_eq!(s.sessions[0].status, Status::Idle);
        assert_eq!(s.sessions[0].finished, None);
        assert!(s.permissions.is_empty());
    }

    #[test]
    fn stop_failure_sets_finished_error() {
        let mut s = State::default();
        go(&mut s, "StopFailure", "a", json!({}));
        assert_eq!(s.sessions[0].status, Status::Idle);
        assert_eq!(s.sessions[0].finished, Some(Finish::Error));
    }

    #[test]
    fn session_end_removes_session_and_its_permissions() {
        let mut s = State::default();
        perm(&mut s, "a", "Bash");
        perm(&mut s, "b", "Bash");
        go(&mut s, "SessionEnd", "a", json!({}));
        assert_eq!(s.sessions.len(), 1);
        assert_eq!(s.permissions.len(), 1);
        assert_eq!(s.permissions[0].session_id, "b");
    }

    #[test]
    fn permission_request_sets_waiting_and_returns_req_id() {
        let mut s = State::default();
        let id = perm(&mut s, "a", "Bash");
        assert_eq!(status(&s, "a"), Status::Waiting(WaitKind::Permission));
        assert_eq!(s.permissions[0].req_id, id);
        assert_eq!(s.permissions[0].tool, "Bash");
        assert!(!s.permissions[0].timed_out);
    }

    #[test]
    fn permission_request_fills_verb_detail_and_full() {
        let raw = serde_json::from_str(include_str!("../tests/fixtures/PermissionRequest-PowerShell.json")).unwrap();
        let mut s = State::default();
        s.apply(&parse(&raw).unwrap(), Pids::default(), 1);
        let p = &s.permissions[0];
        assert_eq!((p.verb.as_str(), p.detail.as_str(), p.full.as_str()), ("Wants to run a command", "mkdir probe1", "mkdir probe1"));
    }

    #[test]
    fn permission_request_for_ask_user_question_is_a_question() {
        let mut s = State::default();
        let r = go(&mut s, "PermissionRequest", "a", json!({"tool_name": "AskUserQuestion"}));
        assert_eq!(r, None);
        assert!(s.permissions.is_empty());
        assert_eq!(status(&s, "a"), Status::Waiting(WaitKind::Question));
    }

    #[test]
    fn two_permissions_same_session_queue_in_order() {
        let mut s = State::default();
        let first = perm(&mut s, "a", "Bash");
        let second = perm(&mut s, "a", "Write");
        assert!(second > first);
        assert_eq!(s.permissions.front().unwrap().req_id, first);
        s.resolve(first);
        assert_eq!(s.permissions.len(), 1);
        assert_eq!(s.permissions[0].req_id, second);
        assert_eq!(status(&s, "a"), Status::Waiting(WaitKind::Permission));
        s.resolve(second);
        assert_eq!(status(&s, "a"), Status::Working);
    }

    #[test]
    fn timeout_marks_permission_timed_out_and_wait_other() {
        let mut s = State::default();
        let id = perm(&mut s, "a", "Bash");
        s.timeout(id);
        assert!(s.permissions[0].timed_out);
        assert_eq!(status(&s, "a"), Status::Waiting(WaitKind::Other));
    }

    #[test]
    fn stop_with_pending_card_drops_it_and_goes_idle() {
        for (name, fin) in [("Stop", Finish::Ok), ("StopFailure", Finish::Error)] {
            let mut s = State::default();
            let id = perm(&mut s, "a", "Bash");
            perm(&mut s, "b", "Bash");
            go(&mut s, name, "a", json!({}));
            assert!(s.permissions.iter().all(|p| p.session_id == "b"), "{name}");
            assert_eq!(status(&s, "a"), Status::Idle, "{name}");
            assert_eq!(s.sessions[0].finished, Some(fin));
            s.resolve(id);
            assert_eq!(status(&s, "a"), Status::Idle, "resolve after {name} must not set Working");
        }
    }

    #[test]
    fn stop_drops_timed_out_card_and_goes_idle() {
        let mut s = State::default();
        let id = perm(&mut s, "a", "Bash");
        s.timeout(id);
        go(&mut s, "Stop", "a", json!({}));
        assert!(s.permissions.is_empty());
        assert_eq!(status(&s, "a"), Status::Idle);
    }

    #[test]
    fn prompt_drops_all_cards_and_works() {
        let mut s = State::default();
        let id = perm(&mut s, "a", "Bash");
        s.timeout(id);
        perm(&mut s, "a", "Write");
        go(&mut s, "UserPromptSubmit", "a", json!({}));
        assert!(s.permissions.is_empty());
        assert_eq!(status(&s, "a"), Status::Working);
    }

    #[test]
    fn later_event_drops_timed_out_card_so_notification_counts() {
        let mut s = State::default();
        let id = perm(&mut s, "a", "Bash");
        s.timeout(id);
        go(&mut s, "Notification", "a", json!({"notification_type": "needs_input"}));
        assert_eq!(s.permissions.len(), 1, "Notification keeps the timed-out card");
        go(&mut s, "PostToolUse", "a", json!({"tool_name": "Bash"}));
        assert!(s.permissions.is_empty());
        assert_eq!(status(&s, "a"), Status::Working);
        go(&mut s, "Notification", "a", json!({"notification_type": "needs_input"}));
        assert_eq!(status(&s, "a"), Status::Waiting(WaitKind::Other));
    }

    #[test]
    fn later_event_keeps_pending_card() {
        let mut s = State::default();
        let old = perm(&mut s, "a", "Bash");
        s.timeout(old);
        let new = perm(&mut s, "a", "Write");
        go(&mut s, "PostToolUse", "a", json!({"tool_name": "Read"}));
        let ids: Vec<_> = s.permissions.iter().map(|p| p.req_id).collect();
        assert_eq!(ids, vec![new]);
        assert_eq!(status(&s, "a"), Status::Waiting(WaitKind::Permission));
    }

    #[test]
    fn answering_later_card_after_timeout_is_not_waiting() {
        let mut s = State::default();
        let old = perm(&mut s, "a", "Bash");
        s.timeout(old);
        go(&mut s, "PreToolUse", "a", json!({"tool_name": "Write"}));
        let new = perm(&mut s, "a", "Write");
        s.resolve(new);
        assert!(s.permissions.is_empty());
        assert_eq!(status(&s, "a"), Status::Working);
    }

    #[test]
    fn gated_timeout_removes_card() {
        let mut s = State::default();
        let id = go(&mut s, "PreToolUse", "a", json!({"tool_name": "PowerShell", "tool_input": {"command": "git push"}, "gated": true})).unwrap();
        s.timeout(id);
        assert!(s.permissions.is_empty());
        assert_eq!(status(&s, "a"), Status::Working);
    }

    #[test]
    fn failure_and_denied_events_clear_non_permission_waiting() {
        for name in ["StopFailure", "PostToolUseFailure", "PermissionDenied"] {
            let mut s = State::default();
            go(&mut s, "Notification", "a", json!({"notification_type": "needs_input"}));
            assert_eq!(status(&s, "a"), Status::Waiting(WaitKind::Other));
            go(&mut s, name, "a", json!({"tool_name": "Bash"}));
            assert!(!matches!(status(&s, "a"), Status::Waiting(_)), "{name}");
        }
    }

    #[test]
    fn gated_pretooluse_queues_permission_with_gated_verb() {
        let mut s = State::default();
        let id = go(&mut s, "PreToolUse", "a", json!({"tool_name": "PowerShell", "tool_input": {"command": "git push"}, "gated": true}));
        assert!(id.is_some());
        let p = &s.permissions[0];
        assert_eq!((p.verb.as_str(), p.detail.as_str(), p.full.as_str()), ("Wants to run a gated command", "git push", "git push"));
        assert_eq!(status(&s, "a"), Status::Waiting(WaitKind::Permission));
    }

    #[test]
    fn ungated_pretooluse_never_queues() {
        let mut s = State::default();
        let id = go(&mut s, "PreToolUse", "a", json!({"tool_name": "PowerShell", "tool_input": {"command": "git push"}}));
        assert_eq!(id, None);
        assert!(s.permissions.is_empty());
    }

    #[test]
    fn pretooluse_ask_user_question_sets_waiting_question() {
        let mut s = State::default();
        go(&mut s, "PreToolUse", "a", json!({"tool_name": "AskUserQuestion"}));
        assert_eq!(status(&s, "a"), Status::Waiting(WaitKind::Question));
    }

    #[test]
    fn any_later_event_clears_waiting() {
        let mut s = State::default();
        go(&mut s, "PreToolUse", "a", json!({"tool_name": "AskUserQuestion"}));
        go(&mut s, "PostToolUse", "a", json!({"tool_name": "AskUserQuestion"}));
        assert_eq!(status(&s, "a"), Status::Working);
        go(&mut s, "Notification", "a", json!({"notification_type": "needs_input"}));
        assert_eq!(status(&s, "a"), Status::Waiting(WaitKind::Other));
        go(&mut s, "Stop", "a", json!({}));
        assert_eq!(status(&s, "a"), Status::Idle);
    }

    #[test]
    fn pending_permission_survives_other_events() {
        let mut s = State::default();
        perm(&mut s, "a", "Bash");
        go(&mut s, "PostToolUse", "a", json!({"tool_name": "Read"}));
        assert_eq!(s.permissions.len(), 1);
        assert_eq!(status(&s, "a"), Status::Waiting(WaitKind::Permission));
    }

    #[test]
    fn notification_needs_input_sets_waiting_other_unless_card_open() {
        let mut s = State::default();
        go(&mut s, "Notification", "a", json!({"notification_type": "needs_input"}));
        assert_eq!(status(&s, "a"), Status::Waiting(WaitKind::Other));
        perm(&mut s, "b", "Bash");
        go(&mut s, "Notification", "b", json!({"notification_type": "needs_input"}));
        assert_eq!(status(&s, "b"), Status::Waiting(WaitKind::Permission));
        go(&mut s, "PreToolUse", "c", json!({"tool_name": "AskUserQuestion"}));
        go(&mut s, "Notification", "c", json!({"notification_type": "needs_input"}));
        assert_eq!(status(&s, "c"), Status::Waiting(WaitKind::Question));
    }

    #[test]
    fn notification_idle_permission_and_agent_completed_ignored() {
        let mut s = State::default();
        go(&mut s, "UserPromptSubmit", "a", json!({}));
        for t in ["idle_prompt", "permission_prompt", "agent_completed"] {
            go(&mut s, "Notification", "a", json!({"notification_type": t}));
            assert_eq!(status(&s, "a"), Status::Working, "{t}");
        }
    }

    #[test]
    fn todos_apply_on_post_tool_use() {
        let mut s = State::default();
        go(&mut s, "PostToolUse", "a", json!({"tool_name": "TaskCreate",
            "tool_input": {"subject": "X"}, "tool_response": {"task": {"id": "1"}}}));
        go(&mut s, "PostToolUse", "a", json!({"tool_name": "TaskCreate",
            "tool_input": {"subject": "Y"}, "tool_response": {"task": {"id": "2"}}}));
        go(&mut s, "PostToolUse", "a", json!({"tool_name": "TaskUpdate",
            "tool_input": {"taskId": "2", "status": "completed"}}));
        go(&mut s, "PostToolUse", "a", json!({"tool_name": "TaskUpdate",
            "tool_input": {"taskId": "9", "status": "completed"}}));
        let t = &s.sessions[0].todos;
        assert_eq!(t.len(), 2);
        assert_eq!(t[1].status, TodoStatus::Completed);
        go(&mut s, "PostToolUse", "a", json!({"tool_name": "TaskUpdate",
            "tool_input": {"taskId": "1", "status": "deleted"}}));
        go(&mut s, "PostToolUse", "a", json!({"tool_name": "TaskUpdate",
            "tool_input": {"taskId": "2", "subject": "Z"}}));
        assert_eq!(s.sessions[0].todos.len(), 1);
        assert_eq!(s.sessions[0].todos[0].subject, "Z");
        go(&mut s, "PostToolUse", "a", json!({"tool_name": "TodoWrite",
            "tool_input": {"todos": [{"content": "A", "status": "pending"}]}}));
        assert_eq!(s.sessions[0].todos[0].subject, "A");
        assert_eq!(s.sessions[0].todos.len(), 1);
    }

    #[test]
    fn task_update_with_subject_for_unknown_id_is_ignored() {
        let mut s = State::default();
        go(&mut s, "PostToolUse", "a", json!({"tool_name": "TaskUpdate",
            "tool_input": {"taskId": "9", "subject": "Ghost", "status": "completed"}}));
        assert!(s.sessions[0].todos.is_empty());
        go(&mut s, "PostToolUse", "a", json!({"tool_name": "TaskCreate",
            "tool_input": {"subject": "X"}, "tool_response": {"task": {"id": "1"}}}));
        go(&mut s, "PostToolUse", "a", json!({"tool_name": "TaskUpdate",
            "tool_input": {"taskId": "1", "subject": "Y", "status": "completed"}}));
        assert_eq!(s.sessions[0].todos, vec![Todo { id: "1".into(), subject: "Y".into(), status: TodoStatus::Completed }]);
    }

    fn todo(id: &str, status: TodoStatus) -> Todo {
        Todo { id: id.into(), subject: id.into(), status }
    }

    #[test]
    fn set_todos_replaces_for_known_session_only() {
        let mut s = State::default();
        go(&mut s, "SessionStart", "a", json!({}));
        s.set_todos("a", vec![todo("A", TodoStatus::Pending)]);
        s.set_todos("zzz", vec![todo("B", TodoStatus::Pending)]);
        assert_eq!(s.sessions.len(), 1);
        assert_eq!(s.sessions[0].todos, vec![todo("A", TodoStatus::Pending)]);
    }

    #[test]
    fn new_task_after_all_done_starts_fresh_list() {
        let mut todos = vec![todo("A", TodoStatus::Completed), todo("B", TodoStatus::Completed)];
        apply_todo(&mut todos, TodoChange::Upsert(todo("C", TodoStatus::Pending)));
        assert_eq!(todos, vec![todo("C", TodoStatus::Pending)]);
    }

    #[test]
    fn new_task_while_some_open_appends() {
        let mut todos = vec![todo("A", TodoStatus::Completed), todo("B", TodoStatus::InProgress)];
        apply_todo(&mut todos, TodoChange::Upsert(todo("C", TodoStatus::Pending)));
        let ids: Vec<_> = todos.iter().map(|t| t.id.as_str()).collect();
        assert_eq!(ids, vec!["A", "B", "C"]);
    }

    #[test]
    fn upsert_existing_id_never_clears() {
        let mut todos = vec![todo("A", TodoStatus::Completed)];
        apply_todo(&mut todos, TodoChange::Upsert(todo("A", TodoStatus::Pending)));
        assert_eq!(todos, vec![todo("A", TodoStatus::Pending)]);
    }

    #[test]
    fn pick_color_avoids_used() {
        for seed in 0..200 {
            assert!([1, 4].contains(&pick_color(&[0, 2, 3, 5], seed)), "seed {seed}");
        }
    }

    #[test]
    fn pick_color_any_when_all_used() {
        for seed in 0..200 {
            assert!(pick_color(&[0, 1, 2, 3, 4, 5], seed) < 6);
        }
    }

    #[test]
    fn pick_color_spreads() {
        let seen: std::collections::HashSet<_> = (0..200).map(|seed| pick_color(&[], seed)).collect();
        assert!(seen.len() >= 4);
    }

    #[test]
    fn six_sessions_get_six_distinct_colors() {
        let mut s = State::default();
        for i in 0..6 {
            go(&mut s, "SessionStart", &i.to_string(), json!({}));
        }
        let mut colors: Vec<_> = s.sessions.iter().map(|x| x.color).collect();
        colors.sort();
        assert_eq!(colors, vec![0, 1, 2, 3, 4, 5]);
    }

    #[test]
    fn freed_color_is_the_only_one_reused() {
        let mut s = State::default();
        for i in 0..6 {
            go(&mut s, "SessionStart", &i.to_string(), json!({}));
        }
        let freed = s.sessions[2].color;
        go(&mut s, "SessionEnd", "2", json!({}));
        go(&mut s, "SessionStart", "new", json!({}));
        assert_eq!(s.sessions.last().unwrap().color, freed);
    }

    #[test]
    fn name_follows_cwd() {
        let mut s = State::default();
        go(&mut s, "SessionStart", "a", json!({}));
        go(&mut s, "PreToolUse", "a", json!({"cwd": r"D:\elsewhere\proj", "tool_name": "Bash"}));
        assert_eq!(s.sessions[0].cwd, r"D:\elsewhere\proj");
        assert_eq!((s.sessions[0].parent.as_str(), s.sessions[0].project.as_str()), ("Elsewhere", "Proj"));
        go(&mut s, "PreToolUse", "a", json!({"cwd": "", "tool_name": "Bash"}));
        assert_eq!(s.sessions[0].cwd, r"D:\elsewhere\proj");
        assert_eq!((s.sessions[0].parent.as_str(), s.sessions[0].project.as_str()), ("Elsewhere", "Proj"));
    }

    #[test]
    fn empty_chain_keeps_known_pids() {
        let mut s = State::default();
        s.apply(&ev("SessionStart", "a", json!({})), Pids { claude: Some(7), terminal: Some(8) }, 1);
        s.apply(&ev("PostToolUse", "a", json!({})), crate::procs::find_pids(&[]), 2);
        assert_eq!((s.sessions[0].claude_pid, s.sessions[0].terminal_pid), (Some(7), Some(8)));
    }

    #[test]
    fn changed_at_and_pids_update_per_event() {
        let mut s = State::default();
        s.apply(&ev("SessionStart", "a", json!({})), Pids { claude: Some(7), terminal: Some(8) }, 5);
        s.apply(&ev("Stop", "a", json!({})), Pids::default(), 9);
        let x = &s.sessions[0];
        assert_eq!((x.changed_at, x.claude_pid, x.terminal_pid), (9, Some(7), Some(8)));
    }

    #[test]
    fn finished_at_is_set_only_by_stop() {
        let mut s = State::default();
        s.apply(&ev("Stop", "a", json!({})), Pids::default(), 9);
        s.apply(&ev("Notification", "a", json!({"notification_type": "idle_prompt"})), Pids::default(), 70);
        assert_eq!((s.sessions[0].finished_at, s.sessions[0].changed_at), (9, 70), "idle notice does not restart the label");
    }

    #[test]
    fn dismiss_lasts_until_the_session_stops_waiting() {
        let mut s = State::default();
        go(&mut s, "PreToolUse", "a", json!({"tool_name": "AskUserQuestion"}));
        s.sessions[0].dismissed = true;
        go(&mut s, "PermissionRequest", "a", json!({"tool_name": "AskUserQuestion"}));
        assert!(s.sessions[0].dismissed, "same question");
        go(&mut s, "PostToolUse", "a", json!({"tool_name": "AskUserQuestion"}));
        assert!(!s.sessions[0].dismissed, "answered");
        go(&mut s, "PreToolUse", "a", json!({"tool_name": "AskUserQuestion"}));
        assert!(!s.sessions[0].dismissed, "a new question shows its card");
    }

    #[test]
    fn mark_seen_clears_finished() {
        let mut s = State::default();
        go(&mut s, "Stop", "a", json!({}));
        s.mark_seen("a");
        assert_eq!(s.sessions[0].finished, None);
    }

    #[test]
    fn exited_removes_that_pids_sessions() {
        let mut s = State::default();
        s.apply(&ev("SessionStart", "a", json!({})), Pids { claude: Some(1), terminal: None }, 1);
        s.apply(&ev("SessionStart", "b", json!({})), Pids { claude: Some(2), terminal: None }, 1);
        go(&mut s, "SessionStart", "c", json!({}));
        perm(&mut s, "a", "Bash");
        s.exited(1);
        let ids: Vec<_> = s.sessions.iter().map(|x| x.id.as_str()).collect();
        assert_eq!(ids, vec!["b", "c"]);
        assert!(s.permissions.is_empty());
    }

    #[test]
    fn prune_drops_stale_pidless_sessions_unless_waiting() {
        let mut s = State::default();
        go(&mut s, "SessionStart", "stale", json!({}));
        perm(&mut s, "waiting", "Bash");
        let now = 1 + 30 * 60 * 1000;
        s.apply(&ev("PostToolUse", "fresh", json!({})), Pids::default(), now - 1000);
        s.prune(now);
        let ids: Vec<_> = s.sessions.iter().map(|x| x.id.as_str()).collect();
        assert_eq!(ids, vec!["waiting", "fresh"]);
    }

    #[test]
    fn is_empty_true_only_with_no_sessions() {
        let mut s = State::default();
        assert!(s.is_empty());
        go(&mut s, "SessionStart", "a", json!({}));
        assert!(!s.is_empty());
        go(&mut s, "SessionEnd", "a", json!({}));
        assert!(s.is_empty());
    }
}
