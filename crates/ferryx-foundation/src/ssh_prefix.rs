pub const REMOTE_PREFIX: &str = "ssh:";

pub fn is_remote(id: &str) -> bool {
    id.starts_with(REMOTE_PREFIX)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remote_prefix_identifies_ssh_ids() {
        assert_eq!(REMOTE_PREFIX, "ssh:");
        assert!(is_remote("ssh:deadbeef"));
        assert!(!is_remote("local-ws"));
        assert!(!is_remote(""));
    }
}
