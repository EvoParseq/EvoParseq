//! Only the three hex APIs used by the selected Nostr 0.45 implementation.
//! Forward to maintained upstream code without its optional heapless adapter;
//! Nostr's ^0.10 dependency otherwise retains vulnerable heapless 0.8 even in
//! std builds due to unsupported cfg(feature) target dependencies.
#![cfg_attr(not(feature = "std"), no_std)]
#[cfg(feature = "alloc")]
pub use faster_hex_current::hex_string;
pub use faster_hex_current::{hex_decode, hex_encode};
