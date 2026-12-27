#[test]
fn ssh_tunnel_capability_absent_on_windows() {
    use crate::daemon::protocol::SSH_TUNNEL_CAPABILITY;
    use crate::daemon::server::{capability_vector, Target};
    for local in [true, false] {
        assert!(!capability_vector(local, Target::current()).contains(&SSH_TUNNEL_CAPABILITY));
    }
}
