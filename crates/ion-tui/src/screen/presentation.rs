use super::{Frame, ShadowDiff};
use std::{
    io::Write,
    sync::atomic::{AtomicU64, Ordering},
};

/// A focused choice is confirmable only after its frame has reached the terminal.
/// A repaint may be in flight while the previous choice remains visible.
pub struct Presentation<T> {
    pending: Option<(u64, T)>,
    visible: Option<T>,
    confirmation: Option<u64>,
}

impl<T> Default for Presentation<T> {
    fn default() -> Self {
        Self {
            pending: None,
            visible: None,
            confirmation: None,
        }
    }
}

impl<T> Presentation<T> {
    pub fn stage(&mut self, frame: &mut Frame, value: T) {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        frame.focus = Some(id);
        self.pending = Some((id, value));
    }

    pub fn acknowledge<W: Write>(&mut self, out: &ShadowDiff<W>) {
        let focus = out.shadow().and_then(|frame| frame.focus);
        if let Some((_, value)) = self.pending.take_if(|(id, _)| Some(*id) == focus) {
            self.visible = Some(value);
        }
    }

    /// Stable across repaints, revoked when the selection is invalidated.
    pub fn confirmation_id(&mut self) -> u64 {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        *self
            .confirmation
            .get_or_insert_with(|| NEXT.fetch_add(1, Ordering::Relaxed))
    }

    pub fn visible(&self) -> Option<&T> {
        self.visible.as_ref()
    }

    pub fn invalidate(&mut self) {
        *self = Self::default();
    }
}

#[test]
fn only_the_published_focus_can_be_confirmed() -> std::io::Result<()> {
    let mut out = ShadowDiff::new(Vec::new());
    let mut file = Presentation::default();
    let mut menu = Presentation::default();
    let mut frame = Frame::new(20, 4);
    file.stage(&mut frame, "src/main.rs");
    menu.stage(&mut frame, 7);
    out.paint(frame)?;
    file.acknowledge(&out);
    menu.acknowledge(&out);
    assert_eq!(file.visible(), None);
    assert_eq!(menu.visible(), Some(&7));

    let mut next = Frame::new(20, 4);
    menu.stage(&mut next, 8);
    menu.acknowledge(&out);
    assert_eq!(menu.visible(), Some(&7));
    menu.invalidate();
    out.paint(next)?;
    menu.acknowledge(&out);
    assert_eq!(menu.visible(), None);
    Ok(())
}
