//! The system's random numbers. On the desktop that is `ring`'s own `SystemRandom`; in a browser
//! ring has none on wasm32-unknown-unknown (its `SecureRandom` is sealed and unimplemented there),
//! so the Web Crypto API fills through getrandom instead. Co-Work's sockets do not exist in a
//! browser either, but the handshake's arithmetic is the same code either way.

/// Random numbers from wherever this build runs.
pub(crate) struct SysRand;

impl SysRand {
    pub(crate) fn fill(&self, dest: &mut [u8]) -> Result<(), ring::error::Unspecified> {
        #[cfg(not(target_arch = "wasm32"))]
        {
            use ring::rand::SecureRandom;
            ring::rand::SystemRandom::new().fill(dest)
        }
        #[cfg(target_arch = "wasm32")]
        {
            getrandom::fill(dest).map_err(|_| ring::error::Unspecified)
        }
    }
}
