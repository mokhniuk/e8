pub mod classify;
pub mod cleanup;
pub mod deflate;
pub mod events;
pub mod codec;
pub mod crypt;
pub mod filters;
pub mod foreign;
pub mod format;
pub mod lr;
pub mod mem;
pub mod sdk;
mod sevenz;
pub mod pack;
pub mod pcm;
pub mod jpeg;
pub mod mp3;
pub mod pix;
pub mod rc;
pub mod repair;
pub mod unpack;

/// See [`mem`]: big buffers are mapped directly so that freeing them frees memory.
#[global_allocator]
static ALLOC: mem::Alloc = mem::Alloc;
