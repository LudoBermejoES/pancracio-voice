//! macOS microphone permission, asked on every `listen` (the user can change it in Settings
//! at any time). The only module with `unsafe`: Objective-C message sends.
#![allow(unsafe_code)]

use block2::RcBlock;
use objc2::runtime::Bool;
use objc2_av_foundation::{AVAuthorizationStatus, AVCaptureDevice, AVMediaTypeAudio};
use pancracio_voice_core::protocol::ErrorCode;
use std::sync::mpsc;

/// `Ok` when capture is allowed. `notDetermined` shows the system prompt and blocks until the
/// user answers; `denied` and `restricted` give `mic_denied`.
pub fn ensure_microphone() -> Result<(), (ErrorCode, String)> {
    let denied = || {
        (
            ErrorCode::MicDenied,
            "microphone access is denied".to_string(),
        )
    };
    // SAFETY: `AVMediaTypeAudio` is a constant string exported by AVFoundation.
    let media = unsafe { AVMediaTypeAudio }.ok_or_else(denied)?;
    // SAFETY: a plain class method with a valid NSString argument.
    let status = unsafe { AVCaptureDevice::authorizationStatusForMediaType(media) };
    match status {
        AVAuthorizationStatus::Authorized => Ok(()),
        AVAuthorizationStatus::NotDetermined => {
            let (tx, rx) = mpsc::channel();
            let handler = RcBlock::new(move |granted: Bool| {
                let _ = tx.send(granted.as_bool());
            });
            // SAFETY: the block outlives the call, and the system copies it if it needs it longer.
            unsafe {
                AVCaptureDevice::requestAccessForMediaType_completionHandler(media, &handler);
            }
            match rx.recv() {
                Ok(true) => Ok(()),
                _ => Err(denied()),
            }
        }
        _ => Err(denied()),
    }
}
