// task.rs — Kanban tasks as units of work: roles of the sessions in a task,
// moves between phases, worker sessions, and the `orchestra task` CLI.

use crate::session::Phase;

/// The part a session plays in a Kanban task.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Role {
    Orchestrator,
    Implementer,
    Tester,
    Reviewer,
}

impl Role {
    pub const ALL: [Role; 4] = [Role::Orchestrator, Role::Implementer, Role::Tester, Role::Reviewer];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Orchestrator => "orchestrator",
            Self::Implementer => "implementer",
            Self::Tester => "tester",
            Self::Reviewer => "reviewer",
        }
    }

    /// Exact role names only, ignoring case and surrounding spaces.
    pub fn parse(s: &str) -> Option<Self> {
        let s = s.trim().to_ascii_lowercase();
        Self::ALL.into_iter().find(|r| r.as_str() == s)
    }

    /// The phase this role works in.
    pub fn phase(self) -> Phase {
        match self {
            Self::Orchestrator => Phase::Plan,
            Self::Implementer => Phase::Implementation,
            Self::Tester => Phase::Testing,
            Self::Reviewer => Phase::Review,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn role_roundtrip() {
        for r in Role::ALL {
            assert_eq!(Role::parse(r.as_str()), Some(r));
        }
        assert_eq!(Role::parse(" Implementer "), Some(Role::Implementer));
        assert_eq!(Role::parse("impl"), None);
        assert_eq!(Role::Reviewer.phase(), Phase::Review);
    }
}
