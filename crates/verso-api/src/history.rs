use std::collections::{HashSet, VecDeque};

use verso_core::objects::Revision;
use verso_core::store::is_valid_object_name;

use crate::{ApiError, ErrorCode};

/// Which revisions of a document to list: the arguments of `Document.revisions`.
#[derive(Debug, Clone, Default)]
pub struct Walk {
    head: Option<String>,
    first: Option<usize>,
    since: Option<String>,
    from: Option<Vec<String>>,
}

impl Walk {
    /// `head` and all of its ancestors. None if there is no `head`.
    pub fn from_head(head: Option<&str>) -> Self {
        Walk {
            head: head.map(str::to_string),
            ..Walk::default()
        }
    }

    /// Fails with `INVALID_INPUT` for arguments that are wrong for any document.
    pub(crate) fn new(
        head: Option<&str>,
        first: Option<i32>,
        since: Option<String>,
        from: Option<Vec<String>>,
    ) -> Result<Self, ApiError> {
        let first = match first {
            Some(first) => match usize::try_from(first) {
                Ok(first) if first > 0 => Some(first),
                _ => return Err(invalid("`first` must be at least 1")),
            },
            None => None,
        };
        // Before a backend sees them, as they can be names of files there.
        for id in since.iter().chain(from.iter().flatten()) {
            if !is_valid_object_name(id) {
                return Err(unknown_revision(id));
            }
        }
        Ok(Walk {
            first,
            since,
            from,
            ..Walk::from_head(head)
        })
    }

    /// Find the revisions, breadth-first: by the fewest steps from the start, and in
    /// the order of the parents where a merge has two. `read` gives a revision, or
    /// `None` if the document doesn't have it, and is called once for each at most.
    ///
    /// Reads no more than it lists, except with `since`: then also that revision and
    /// all of its ancestors.
    pub fn run(
        &self,
        mut read: impl FnMut(&str) -> Result<Option<Revision>, ApiError>,
    ) -> Result<Vec<Revision>, ApiError> {
        let mut visited = HashSet::new();
        if let Some(since) = &self.since {
            let since = read(since)?.ok_or_else(|| unknown_revision(since))?;
            visited.insert(since.rev_id);
            let mut stack = since.parents;
            while let Some(id) = stack.pop() {
                if visited.insert(id.clone()) {
                    stack.extend(read(&id)?.ok_or_else(|| missing_revision(&id))?.parents);
                }
            }
        }
        // Each with its revision, if that was read already.
        let mut queue: VecDeque<(String, Option<Revision>)> = VecDeque::new();
        match &self.from {
            // All of them first, so that a wrong one is an error also if the list
            // would end before it.
            Some(from) => {
                let mut given = HashSet::new();
                for id in from.iter().filter(|id| !visited.contains(*id)) {
                    if given.insert(id) {
                        let revision = read(id)?.ok_or_else(|| unknown_revision(id))?;
                        queue.push_back((id.clone(), Some(revision)));
                    }
                }
            }
            None => queue.extend(self.head.iter().map(|id| (id.clone(), None))),
        }
        // A revision given in `from` is the start of its own part of the list, so it
        // is always reached there first.
        let mut found = Vec::new();
        while let Some((id, revision)) = queue.pop_front() {
            if self.first.is_some_and(|first| found.len() >= first) {
                break;
            }
            if !visited.insert(id.clone()) {
                continue;
            }
            let revision = match revision {
                Some(revision) => revision,
                None => read(&id)?.ok_or_else(|| missing_revision(&id))?,
            };
            queue.extend(revision.parents.iter().map(|id| (id.clone(), None)));
            found.push(revision);
        }
        Ok(found)
    }
}

fn invalid(message: impl Into<String>) -> ApiError {
    ApiError::new(ErrorCode::InvalidInput, message)
}

fn unknown_revision(id: &str) -> ApiError {
    invalid(format!("the document has no revision {id:?}"))
}

/// A revision that others have as a parent, or that is the current one.
fn missing_revision(id: &str) -> ApiError {
    ApiError::internal(format!("revision {id} is missing from the document"))
}
