// Copyright 2026 The gVisor Authors.
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     https://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

//! `protobuf.ToTimestamp`.

use std::time::{SystemTime, UNIX_EPOCH};

/// Seconds from 0001-01-01 to 1970-01-01: Go's zero `time.Time`, which
/// `protobuf.ToTimestamp` turns into this timestamp for a process that has
/// not exited.
const GO_ZERO_SECONDS: i64 = -62_135_596_800;

/// Converts a time to a protobuf timestamp; `None` is Go's zero time.
pub fn to_timestamp(t: Option<SystemTime>) -> prost_types::Timestamp {
    let Some(t) = t else {
        return prost_types::Timestamp {
            seconds: GO_ZERO_SECONDS,
            nanos: 0,
        };
    };
    match t.duration_since(UNIX_EPOCH) {
        Ok(d) => prost_types::Timestamp {
            seconds: d.as_secs() as i64,
            nanos: d.subsec_nanos() as i32,
        },
        Err(e) => {
            let d = e.duration();
            let mut secs = -(d.as_secs() as i64);
            let mut nanos = -(d.subsec_nanos() as i32);
            if nanos < 0 {
                secs -= 1;
                nanos += 1_000_000_000;
            }
            prost_types::Timestamp {
                seconds: secs,
                nanos,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn zero_and_epoch() {
        assert_eq!(to_timestamp(None).seconds, -62_135_596_800);
        let t = to_timestamp(Some(UNIX_EPOCH + Duration::new(5, 7)));
        assert_eq!((t.seconds, t.nanos), (5, 7));
        let t = to_timestamp(Some(UNIX_EPOCH - Duration::new(1, 500_000_000)));
        assert_eq!((t.seconds, t.nanos), (-2, 500_000_000));
    }
}
