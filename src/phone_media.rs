//! Recordings, voicemail and dial-in of phone calls: S14-15 writes them. Until then a line takes no recording and no
//! voicemail, and the record buttons are not offered (`recordings: false`).

use ferrum_kernel::{Ctx, Doc, Error, HookCtx, Kernel, Result, SiteResponse, Tx};
use serde_json::Value;
use uuid::Uuid;

pub(crate) async fn check_line(_hc: &mut HookCtx<'_>, _doc: &Doc) -> Result<()> {
    Ok(())
}

pub(crate) async fn on_answer(_k: &Kernel, _tx: &mut Tx, _tenant: Uuid, _call: Uuid, _line: Uuid) -> Result<()> {
    Ok(())
}

pub(crate) async fn action(_hc: &mut HookCtx<'_>, _name: &str, _doc: &Doc, _params: &Value) -> Result<Value> {
    Err(Error::Unavailable("call recordings are not set up on this server".into()))
}

pub(crate) async fn egress_ended(_k: &Kernel, _tenant: Uuid, _info: &Value) -> Result<()> {
    Ok(())
}

pub(crate) fn voicemail_on() -> bool {
    false
}

pub(crate) fn recordings_on() -> bool {
    false
}

pub(crate) async fn to_voicemail(_k: &Kernel, _tx: &mut Tx, _tenant: Uuid, _call: Uuid, _line: Uuid, _room: &str) -> Result<()> {
    Err(Error::Unavailable("voicemail is not set up on this server".into()))
}

pub(crate) async fn playback(_k: &Kernel, _ctx: &Ctx, _call: Uuid) -> Result<SiteResponse> {
    Err(Error::NotFound("recording".into()))
}
