//! # uft8
//!
//! FT8 protocol core for microcontrollers. A 77-bit payload goes in; CRC-14, the LDPC(174, 91)
//! codeword and 79 Gray-mapped tones come out. Soft channel bits come back as a CRC-checked payload.
//! `no_std`, no allocation, integers only.
//!
//! - [`message`]: 77-bit text: standard type 1 only.
//! - [`crc`]: CRC-14, polynomial [`CRC_POLY`].
//! - [`encode`]: the generator matrix and the `S7 D29 S7 D29 S7` frame.
//! - [`ldpc`]: scaled min-sum decoder. A positive LLR favours bit 0.
//! - [`waterfall`]: batch receiver. Complex-baseband `FrontEnd<64>`, 4-bit log waterfall, 21-symbol
//!   Costas search. Capture and LDPC share one scratch union so this receiver fits the slot.

#![no_std]
#![allow(clippy::needless_range_loop)] // indexed loops read better in the decoder

pub mod constants;
pub mod crc;
pub mod encode;
pub mod ldpc;
pub mod message;
pub mod waterfall;

pub use constants::{
    CHECKS, COSTAS, CRC_POLY, CRC_WIDTH, FT8_LENGTH_SYNC, FT8_ND, FT8_NN, FT8_SYNC_OFFSET, GENERATOR, GRAY,
    LDPC_K, LDPC_M, LDPC_N, UNGRAY,
};
pub use crc::{add_crc, crc14, crc14_payload, extract_crc};
pub use encode::{encode174, encode_payload_bits, encode_tones};
pub use ldpc::{demap_log_tones, demap_u8_tones, Ldpc, LDPC_BYTES};
pub use waterfall::{WaterfallHit, WaterfallMode, WaterfallReceiver, SLOT_BUDGET, WATERFALL_BYTES, WF_BINS, WF_HOPS};
pub use message::{
    decode_fields, decode_message, encode_message, encode_std, i3, message_type, n3, DecodedFields, MessageError,
    MessageType, TextBuf, MAX_MSG_LEN,
};
