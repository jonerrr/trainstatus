// Operations shared by all sources stay statically typed inside each arm.
macro_rules! with_source {
    ($kind:ident, $value:expr, |$inner:ident| $body:expr) => {
        match $value {
            $kind::MtaBus($inner) => $body,
            $kind::MtaSubway($inner) => $body,
            $kind::NjtBus($inner) => $body,
        }
    };
}

pub mod archive;
pub mod checkpoint;
pub mod cold;
pub mod compact;
pub mod engine;
pub mod history;
pub mod identity;
pub mod ingestor;
pub mod live;
pub mod native_poll;
pub mod native_state;
pub mod native_types;
pub mod normalize;
pub mod owner;
pub mod samples;
pub mod service;
pub mod source;
pub mod types;

#[cfg(test)]
mod tests;
