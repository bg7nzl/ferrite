//! # uftx
//!
//! FT8 protocol core for microcontrollers. A 77-bit payload goes in; CRC-14, the LDPC(174, 91)
//! codeword and 79 Gray-mapped tones come out. Soft channel bits come back as a CRC-checked payload.
//! `no_std`, no allocation, integers only.
//!
//! - [`message`]: 77-bit text, standard / nonstandard / free text / telemetry.
//! - [`hash`]: 22-bit callsign hash and a 242-byte ring table.
//! - [`crc`]: CRC-14, polynomial [`CRC_POLY`].
//! - [`encode`]: the generator matrix and the `S7 D29 S7 D29 S7` frame.
//! - [`ldpc`]: scaled min-sum decoder. A positive LLR favours bit 0.
//! - [`ft4`]: FT4 protocol. The 105-symbol frame, four sync blocks, the pre-CRC XOR and the 4-tone
//!   soft demapper.
//! - [`ft4rx`]: 24 kHz streaming FT4 receiver. Complex baseband, half-symbol hops, per-track
//!   frequency slope (fixed, configured, or from-zero), a fine block-2 slope estimate, erasure of
//!   the mis-read part of data block 1, and early LDPC at symbol 99. Candidates decode off the DSP
//!   path; payload de-duplication lives in the receiver slot.
//! - [`stream`]: 24 kHz streaming receiver. First-block Costas search, 25 soft tracks, early LDPC.
//!   The whole receiver fits in the 13 KiB decoder slot.
//! - [`waterfall`]: batch receiver. Complex-baseband `FrontEnd<64>`, 4-bit log waterfall, 21-symbol
//!   Costas search. Capture and LDPC share one scratch union so this receiver fits the same slot.

#![no_std]
#![allow(clippy::needless_range_loop)] // indexed loops read better in the decoder

pub mod constants;
pub mod crc;
pub mod display;
pub mod encode;
pub mod ft4;
pub mod ft4rx;
pub mod hash;
pub mod ldpc;
pub mod message;
pub mod stream;
pub mod waterfall;
pub mod wfdisp;

pub use constants::{
    CHECKS, COSTAS, CRC_POLY, CRC_WIDTH, FT8_LENGTH_SYNC, FT8_ND, FT8_NN, FT8_SYNC_OFFSET, GENERATOR, GRAY,
    LDPC_K, LDPC_M, LDPC_N, UNGRAY,
};
pub use crc::{add_crc, crc14, crc14_payload, extract_crc};
pub use display::{CoarseFft, COARSE_BINS, COARSE_STEP_MHZ};
pub use encode::{encode174, encode_payload_bits, encode_tones};
pub use ft4rx::{decode_ft4_cand, Ft4Decoder, Ft4Hit, Ft4Receiver, Ft4StreamCand, FT4RX_BYTES};
pub use hash::{hash22, CallHash, CallHashTable, HashBits, NoHash};
pub use ldpc::{demap_log_tones, demap_u8_tones, Ldpc, LDPC_BYTES};
pub use stream::{decode_stream_cand, Ft8StreamCand, StreamHit, StreamReceiver, BINS, DISPLAY_BINS, ROWS, SLOT_BUDGET, STREAM_BYTES, TRACKS};
pub use waterfall::{WaterfallHit, WaterfallMode, WaterfallReceiver, WATERFALL_BYTES, WF_BINS, WF_HOPS};
pub use wfdisp::{set_spectrum_hook, SpectrumHook, WF_COLS, WF_ROWS};
pub use message::{
    decode_fields, decode_message, encode_free, encode_message, encode_nonstd, encode_std, encode_telemetry, i3,
    message_type, n3, DecodedFields, MessageError, MessageType, TextBuf, MAX_MSG_LEN,
};
