//! Process credentials (real, effective and saved ids), with the
//! reference's rules for changing them and for permission checks.

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Cred {
    pub uid: u32,
    pub gid: u32,
    pub euid: u32,
    pub egid: u32,
    pub suid: u32,
    pub sgid: u32,
}

/// Access bits for [`Cred::permits`].
pub const R: u8 = 4;
pub const W: u8 = 2;
pub const X: u8 = 1;

impl Cred {
    pub const ROOT: Cred = Cred { uid: 0, gid: 0, euid: 0, egid: 0, suid: 0, sgid: 0 };

    pub fn new(uid: u32, gid: u32) -> Self {
        Self { uid, gid, euid: uid, egid: gid, suid: uid, sgid: gid }
    }

    pub fn is_root(&self) -> bool {
        self.euid == 0
    }

    pub fn setuid(&mut self, uid: u32) -> bool {
        if self.euid == 0 {
            self.uid = uid;
            self.euid = uid;
            self.suid = uid;
            true
        } else if uid == self.uid || uid == self.suid {
            self.euid = uid;
            true
        } else {
            false
        }
    }

    pub fn seteuid(&mut self, uid: u32) -> bool {
        let ok = self.euid == 0 || uid == self.uid || uid == self.euid || uid == self.suid;
        if ok {
            self.euid = uid;
        }
        ok
    }

    pub fn setgid(&mut self, gid: u32) -> bool {
        if self.euid == 0 {
            self.gid = gid;
            self.egid = gid;
            self.sgid = gid;
            true
        } else if gid == self.gid || gid == self.sgid {
            self.egid = gid;
            true
        } else {
            false
        }
    }

    pub fn setegid(&mut self, gid: u32) -> bool {
        let ok = self.euid == 0 || gid == self.gid || gid == self.egid || gid == self.sgid;
        if ok {
            self.egid = gid;
        }
        ok
    }

    /// Owner, then group, then other bits; root passes everything.
    pub fn permits(&self, uid: u32, gid: u32, mode: u16, access: u8) -> bool {
        if self.euid == 0 {
            return true;
        }
        let bits = if self.euid == uid {
            (mode >> 6) & 7
        } else if self.egid == gid {
            (mode >> 3) & 7
        } else {
            mode & 7
        } as u8;
        bits & access == access
    }
}

fn rules_match_reference() {
    let mut c = Cred::new(1000, 1000);
    crate::check!(!c.setuid(0));
    crate::check!(!c.permits(0, 0, 0o600, R));
    crate::check!(c.permits(0, 0, 0o604, R));
    crate::check!(c.permits(1000, 0, 0o700, R | W | X));
    crate::check!(!c.permits(1000, 0, 0o070, R));
    // A setuid-root program: euid 0, saved 0; it may drop and regain.
    let mut s = Cred { euid: 0, suid: 0, ..Cred::new(1000, 1000) };
    crate::check!(s.seteuid(1000));
    crate::check!(s.seteuid(0));
    crate::check!(s.setuid(5));
    crate::check_eq!(s, Cred { uid: 5, euid: 5, suid: 5, ..Cred::new(1000, 1000) });
    crate::check!(Cred::ROOT.permits(1, 1, 0, R | W | X));
    c = Cred::new(7, 7);
    crate::check!(c.setgid(7) && !c.setgid(8));
}
crate::ktest!("cred", rules_match_reference);
