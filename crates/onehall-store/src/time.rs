//! Time type shared by every OneHall crate: UTC instants, stored by SeaORM as
//! RFC 3339 text (`timestamp_with_time_zone`).

pub type Timestamp = chrono::DateTime<chrono::Utc>;

pub fn now() -> Timestamp {
    chrono::Utc::now()
}
