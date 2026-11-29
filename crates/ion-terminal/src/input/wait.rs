use std::os::fd::BorrowedFd;

use rustix::event::PollFlags;
use rustix::io::{Errno, Result};

#[cfg(not(target_os = "macos"))]
use rustix::event::{PollFd, poll};
#[cfg(target_os = "macos")]
use {
    rustix::event::{FdSetElement, FdSetIter, fd_set_insert, fd_set_num_elements, select},
    std::os::fd::AsRawFd,
};

#[cfg(not(target_os = "macos"))]
pub(super) struct InputWait<'fd>([PollFd<'fd>; 2]);

#[cfg(not(target_os = "macos"))]
impl<'fd> InputWait<'fd> {
    pub(super) fn new(input: BorrowedFd<'fd>, wake: BorrowedFd<'fd>) -> Result<Self> {
        Ok(Self([
            PollFd::from_borrowed_fd(input, PollFlags::IN),
            PollFd::from_borrowed_fd(wake, PollFlags::IN),
        ]))
    }

    // The wake socket takes priority over any unread terminal bytes.
    pub(super) fn ready(&mut self) -> Result<Option<PollFlags>> {
        poll(&mut self.0, None)?;
        let [input, wake] = &self.0;
        if !wake.revents().is_empty() {
            return Ok(None);
        }
        let flags = input.revents();
        if flags.contains(PollFlags::NVAL) {
            return Err(Errno::BADF);
        }
        Ok(Some(flags))
    }
}

// Darwin's /dev/tty can return POLLNVAL from poll even while the controlling
// terminal is open and readable. select waits on that same descriptor without
// changing which terminal we own (stdin can be redirected).
#[cfg(target_os = "macos")]
pub(super) struct InputWait<'fd> {
    input: BorrowedFd<'fd>,
    wake: BorrowedFd<'fd>,
    bound: i32,
    readers: Vec<FdSetElement>,
}

#[cfg(target_os = "macos")]
impl<'fd> InputWait<'fd> {
    pub(super) fn new(input: BorrowedFd<'fd>, wake: BorrowedFd<'fd>) -> Result<Self> {
        let bound = input
            .as_raw_fd()
            .max(wake.as_raw_fd())
            .checked_add(1)
            .ok_or(Errno::INVAL)?;
        Ok(Self {
            input,
            wake,
            bound,
            readers: vec![FdSetElement::default(); fd_set_num_elements(2, bound)],
        })
    }

    pub(super) fn ready(&mut self) -> Result<Option<PollFlags>> {
        self.readers.fill(FdSetElement::default());
        fd_set_insert(&mut self.readers, self.input.as_raw_fd());
        let wake = self.wake.as_raw_fd();
        fd_set_insert(&mut self.readers, wake);
        // SAFETY: Both descriptors remain borrowed for the call, and readers
        // is sized for every descriptor below bound.
        #[expect(unsafe_code, reason = "Darwin select supports the controlling tty")]
        unsafe {
            select(self.bound, Some(&mut self.readers), None, None, None)?;
        }
        Ok((!FdSetIter::new(&self.readers).any(|fd| fd == wake)).then_some(PollFlags::IN))
    }
}
