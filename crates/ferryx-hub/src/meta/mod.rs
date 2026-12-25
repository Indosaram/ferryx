pub(crate) const ENGINE_RESTARTED_PREFIX_KO: &str = "엔진이 재시작되어 작업이 중단됐습니다";
pub(crate) const ENGINE_RESTARTED_PREFIX_EN: &str = "The engine restarted and interrupted the work";

pub mod backend;
pub mod mhc_fault;
pub mod mhc_profile;
pub mod mhc_stdio;
pub mod mhc_supervisor;
#[cfg(any(feature = "hub-slack", feature = "hub-discord"))]
pub mod omo_client;
pub mod pane;
pub mod protocol;
#[cfg(all(test, unix, feature = "hub-slack"))]
pub(crate) mod rpc_mock;
pub mod supervisor;
