//! Minimal guest-side daemon contract for `zubero-guestd` over `virtio-vsock`.

/// Default `virtio-vsock` port listened on by `zubero-guestd`.
pub const GUESTD_VSOCK_PORT: u32 = 5566;

/// Commands sent from `zubero-vmm` to `zubero-guestd`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GuestCommand {
    Status,
    BlankDisplay,
    PrepareSuspend,
    ResumeComplete,
    Shutdown,
}

/// Guest-side acknowledgement returned to `zubero-vmm`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GuestState {
    pub display_blanked: bool,
    pub suspended: bool,
    pub boot_completed: bool,
}

impl Default for GuestState {
    fn default() -> Self {
        Self {
            display_blanked: false,
            suspended: false,
            boot_completed: true,
        }
    }
}

impl GuestState {
    pub fn handle(&mut self, cmd: GuestCommand) -> &'static str {
        match cmd {
            GuestCommand::Status => "OK status",
            GuestCommand::BlankDisplay => {
                self.display_blanked = true;
                "OK blanked"
            }
            GuestCommand::PrepareSuspend => {
                self.display_blanked = true;
                self.suspended = true;
                "OK suspend_ready"
            }
            GuestCommand::ResumeComplete => {
                self.display_blanked = false;
                self.suspended = false;
                "OK resumed"
            }
            GuestCommand::Shutdown => {
                self.suspended = true;
                "OK shutting_down"
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn suspend_and_resume_lifecycle() {
        let mut s = GuestState::default();
        assert_eq!(s.handle(GuestCommand::PrepareSuspend), "OK suspend_ready");
        assert!(s.display_blanked && s.suspended);
        assert_eq!(s.handle(GuestCommand::ResumeComplete), "OK resumed");
        assert!(!s.display_blanked && !s.suspended);
    }
}
