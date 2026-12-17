/// What the engine knows about a key: `Some(bytes)` is a live value (possibly
/// empty), `None` is a tombstone, meaning the key was deleted.
pub(crate) type Value = Option<Vec<u8>>;
