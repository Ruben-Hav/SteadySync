//! One notification-area icon for two programs: while NearDisk runs, its panel shows SteadySync.
//!
//! The status goes to NearDisk's window every time the panel refreshes. Only an answer of 1 means
//! that NearDisk shows it, so SteadySync has its own icon back as soon as NearDisk is gone.
use crate::native::wide;
use serde::Serialize;
use std::ptr::{null, null_mut};
use windows_sys::Win32::{
    Foundation::*,
    System::DataExchange::COPYDATASTRUCT,
    UI::WindowsAndMessaging::{
        ChangeWindowMessageFilterEx, FindWindowExW, MSGFLT_ALLOW, RegisterWindowMessageW,
        SMTO_ABORTIFHUNG, SendMessageTimeoutW, WM_COPYDATA,
    },
};

/// Says that the data is a card, in the first version of its layout.
const CARD: usize = 0x4e44_0001;
const PATIENCE_MILLISECONDS: u32 = 500;

/// What NearDisk shows, as text that is ready to draw.
#[derive(Debug, Default, PartialEq, Serialize)]
pub struct Card {
    pub title: String,
    pub state: String,
    /// There is nothing left to do. NearDisk gives the state another color then.
    pub done: bool,
    pub tip: String,
    pub rows: Vec<Row>,
}
#[derive(Debug, Default, PartialEq, Serialize)]
pub struct Row {
    pub left: String,
    pub right: String,
    pub warning: bool,
}
/// Hands the card to NearDisk. False when nothing shows it.
pub fn show(window: HWND, card: &Card) -> bool {
    let Ok(text) = serde_json::to_vec(card) else {
        return false;
    };
    let data = COPYDATASTRUCT {
        dwData: CARD,
        cbData: text.len() as u32,
        lpData: text.as_ptr().cast_mut().cast(),
    };
    let class = wide("NearDiskTray");
    let mut other = null_mut();
    loop {
        // More than one can run, such as a test copy.
        other = unsafe { FindWindowExW(null_mut(), other, class.as_ptr(), null()) };
        if other.is_null() {
            return false;
        }
        let mut answer = 0;
        let sent = unsafe {
            SendMessageTimeoutW(
                other,
                WM_COPYDATA,
                window as WPARAM,
                (&raw const data) as LPARAM,
                SMTO_ABORTIFHUNG,
                PATIENCE_MILLISECONDS,
                &mut answer,
            )
        };
        if sent != 0 && answer == 1 {
            return true;
        }
    }
}
/// The message that NearDisk posts after a click on the card. Its LPARAM is the corner of the
/// screen where the panel belongs.
pub fn open_message(window: HWND) -> u32 {
    unsafe {
        let message = RegisterWindowMessageW(wide("NearDisk.OpenCard").as_ptr());
        // NearDisk can have fewer rights than SteadySync. All this does is open the panel.
        ChangeWindowMessageFilterEx(window, message, MSGFLT_ALLOW, null_mut());
        message
    }
}
