//! `LogStore`, local: one shared write-ahead log file per process, carrying records for many objects.

#![forbid(unsafe_code)]
#![warn(missing_docs)]

#[cfg(test)]
mod tests {
    #[test]
    fn it_works() {}
}
