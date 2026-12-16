//! The folder picker behind "Open folder as project" and the request that opened it.
//!
//! A picker is opened for one owner: the machine and profile selected at the time. Its reply
//! names the request it answers, so a folder chosen for an earlier request or another owner is
//! never applied to the current one.

struct Request<Owner> {
    id: u64,
    owner: Owner,
    /// Save the chosen folder as a project at once, instead of only filling in the path field.
    add: bool,
}

/// The open folder picker, if any.
pub(super) struct Picker<Owner> {
    last: u64,
    open: Option<Request<Owner>>,
}

impl<Owner> Default for Picker<Owner> {
    fn default() -> Self {
        Self { last: 0, open: None }
    }
}

impl<Owner: PartialEq> Picker<Owner> {
    #[cfg(test)]
    pub(super) fn open_request(&self) -> Option<u64> {
        self.open.as_ref().map(|request| request.id)
    }

    /// Start a request for `owner` and return its ID, or nothing while a picker is still open.
    pub(super) fn open(&mut self, owner: Owner, add: bool) -> Option<u64> {
        if self.open.is_some() {
            return None;
        }
        self.last = self.last.wrapping_add(1);
        self.open = Some(Request { id: self.last, owner, add });
        Some(self.last)
    }

    /// Close the request this reply answers. Returns whether to add the folder as a project, or
    /// nothing when the reply is for an earlier request or the owner has changed since.
    pub(super) fn settle(&mut self, id: u64, owner: &Owner) -> Option<bool> {
        let request = self.open.take_if(|request| request.id == id)?;
        (request.owner == *owner).then_some(request.add)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_reply_settles_only_the_open_request_for_the_same_owner() {
        let mut picker = Picker::default();
        assert_eq!(picker.settle(1, &"home"), None, "nothing is open");
        let first = picker.open("home", true).unwrap();
        assert_eq!(picker.open("home", false), None, "one picker at a time");
        assert_eq!(picker.open_request(), Some(first));
        assert_eq!(picker.settle(first.wrapping_add(1), &"home"), None);
        assert_eq!(picker.open_request(), Some(first), "another request's reply closes nothing");
        assert_eq!(picker.settle(first, &"home"), Some(true));
        assert_eq!(picker.settle(first, &"home"), None, "a reply is used once");

        let second = picker.open("home", false).unwrap();
        assert_ne!(second, first);
        assert_eq!(picker.settle(second, &"away"), None, "the owner changed");
        assert_eq!(picker.open_request(), None, "the stale request is closed all the same");
        let third = picker.open("away", false).unwrap();
        assert_eq!(picker.settle(third, &"away"), Some(false));
    }
}
