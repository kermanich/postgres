//! The copy agent: the first program in the container of a copy. It starts PostgreSQL, watches it, and is
//! the only one that the engine talks to. `spec5.md`, sections 2 and 4.
//!
//! With one copy there is nothing to elect. Patroni and etcd come under it in step 5.
pub mod backup;
pub mod copy;
pub mod disk;
pub mod http;
pub mod keeper;
pub mod keys;
pub mod run;
pub mod settings;
