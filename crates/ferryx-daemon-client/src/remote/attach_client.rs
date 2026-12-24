
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct AttachSession {
    pub session_id: String,
    pub machine_id: String,
    pub machine_attach_public_key: String,
    pub enrollment_epoch: String,
    pub relay_origin: String,
}
