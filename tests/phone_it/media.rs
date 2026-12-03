//! Recordings, voicemail, retention, erasure and dial-in (S14-15): written with that item.

use super::T;
use uuid::Uuid;

pub async fn all(_t: &T, _vault: &ferrum_kernel::vault::Vault, _line: Uuid) {}
