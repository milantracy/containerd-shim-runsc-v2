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

//! Deadlines with causes, modeling the parts of Go's `context.Context` the
//! shim uses: `WithTimeout`, `WithTimeoutCause`, `Done`, and `Cause`.
//!
//! A [`Ctx`] is a list of deadlines, each with the error `context.Cause`
//! reports when it is the one that fired. Cancellation is never needed
//! beyond deadlines: operations check the deadline at their await points.

use std::time::{Duration, Instant};

use crate::errdefs::{Kind, ShimError};

/// Why a deadline fired.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Cause {
    /// `context.DeadlineExceeded`: "context deadline exceeded".
    Deadline,
    /// `errRunscTimeout`: "runsc operation timed out: context deadline
    /// exceeded" (proc/init.go).
    RunscTimeout,
}

impl Cause {
    /// The error `context.Cause` returns.
    pub fn error(self) -> ShimError {
        match self {
            Cause::Deadline => ShimError::sentinel(Kind::DeadlineExceeded),
            Cause::RunscTimeout => {
                ShimError::new(Kind::DeadlineExceeded, "runsc operation timed out")
            }
        }
    }
}

/// A set of deadlines.
#[derive(Clone, Debug, Default)]
pub struct Ctx {
    deadlines: Vec<(Instant, Cause)>,
}

impl Ctx {
    /// `context.Background()`.
    pub fn background() -> Ctx {
        Ctx::default()
    }

    /// The context of a request whose client set a deadline.
    pub fn with_request_deadline(deadline: Option<Instant>) -> Ctx {
        let mut c = Ctx::default();
        if let Some(d) = deadline {
            c.deadlines.push((d, Cause::Deadline));
        }
        c
    }

    /// `context.WithTimeout` (cause `Deadline`) or `WithTimeoutCause`.
    pub fn with_timeout(&self, d: Duration, cause: Cause) -> Ctx {
        let mut c = self.clone();
        if let Some(t) = Instant::now().checked_add(d) {
            c.deadlines.push((t, cause));
        }
        c
    }

    /// The earliest deadline.
    pub fn deadline(&self) -> Option<Instant> {
        self.deadlines.iter().map(|d| d.0).min()
    }

    /// `ctx.Err() != nil`.
    pub fn expired(&self) -> bool {
        self.cause().is_some()
    }

    /// `context.Cause(ctx)`: the error of the earliest deadline that has
    /// passed. Go reports the first one to fire, which is the earliest.
    pub fn cause(&self) -> Option<ShimError> {
        let now = Instant::now();
        self.deadlines
            .iter()
            .filter(|d| d.0 <= now)
            .min_by_key(|d| d.0)
            .map(|d| d.1.error())
    }

    /// Whether the cause, if any, is `errRunscTimeout`
    /// (`errors.Is(context.Cause(ctx), errRunscTimeout)`).
    pub fn is_runsc_timeout(&self) -> bool {
        let now = Instant::now();
        self.deadlines
            .iter()
            .filter(|d| d.0 <= now)
            .min_by_key(|d| d.0)
            .is_some_and(|d| d.1 == Cause::RunscTimeout)
    }

    /// Completes when the earliest deadline passes (`<-ctx.Done()`).
    pub async fn done(&self) {
        match self.deadline() {
            Some(d) => tokio::time::sleep_until(d.into()).await,
            None => std::future::pending().await,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn earliest_deadline_is_the_cause() {
        let c = Ctx::background();
        assert!(c.cause().is_none());
        let c = c.with_timeout(Duration::ZERO, Cause::RunscTimeout);
        assert_eq!(
            c.cause().unwrap().message(),
            "runsc operation timed out: context deadline exceeded"
        );
        assert!(c.is_runsc_timeout());
        let p = Ctx::with_request_deadline(Some(Instant::now()));
        let c = p.with_timeout(Duration::from_secs(30), Cause::RunscTimeout);
        assert_eq!(c.cause().unwrap().message(), "context deadline exceeded");
        assert!(!c.is_runsc_timeout());
    }
}
