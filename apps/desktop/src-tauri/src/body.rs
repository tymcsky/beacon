//! Bytes the webview sends with a command: a picked file, video frames.

use std::borrow::Cow;

use data_encoding::BASE64;
use tauri::ipc::{InvokeBody, Request};

use crate::CmdResult;

/// The bytes sent with a command. Android's webview can only send text, so
/// there they come as base64 (`Phone.packBytes` in `phone.js`).
pub fn bytes_of<'a>(request: &'a Request<'_>) -> CmdResult<Cow<'a, [u8]>> {
    from_body(request.body())
}

fn from_body(body: &InvokeBody) -> CmdResult<Cow<'_, [u8]>> {
    match body {
        InvokeBody::Raw(bytes) => Ok(bytes.into()),
        InvokeBody::Json(json) => {
            let text = json
                .get("base64")
                .and_then(|v| v.as_str())
                .ok_or("expected a binary body")?;
            BASE64
                .decode(text.as_bytes())
                .map(Cow::Owned)
                .map_err(|_| "the bytes were damaged on the way".into())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bytes_arrive_the_same_either_way() {
        let raw = InvokeBody::Raw(vec![0, 255, 7]);
        let text = InvokeBody::Json(serde_json::json!({ "base64": "AP8H" }));
        assert_eq!(&from_body(&raw).unwrap()[..], [0, 255, 7]);
        assert_eq!(&from_body(&text).unwrap()[..], [0, 255, 7]);
    }

    #[test]
    fn anything_else_is_refused() {
        for json in [
            serde_json::json!({}),
            serde_json::json!([1, 2]),
            serde_json::json!({ "base64": "not base64!" }),
        ] {
            assert!(from_body(&InvokeBody::Json(json)).is_err());
        }
    }
}
