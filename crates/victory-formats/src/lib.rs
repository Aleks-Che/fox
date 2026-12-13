//! Platform-level data formats, shared by every Xbox Series title.
//!
//! Each module is pure (bytes in, bytes out, no I/O): [`abc`] (AS3 bytecode
//! writer for `DoABC` tags), [`texture`] (the GPU's tiled texture layouts and
//! copies to and from linear rows), [`bcpack`] (BCPack decompression), [`gfx`]
//! (Scaleform GFx container/SWF reader and shape patcher), and [`xma`] (XMA2
//! audio decoding).

pub mod abc;
pub mod bcpack;
pub mod gfx;
pub mod texture;
pub mod xma;
