// Copyright 2026 The Jujutsu Authors
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
// https://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

//! In-place migration of Git and colocated Jujutsu repositories.

#[cfg(feature = "git")]
pub mod history;
#[cfg(feature = "git")]
pub mod owner;
pub mod owner_history;
use thiserror::Error;

/// A failed migration. Preflight failures do not alter repository state.
#[derive(Debug, Error)]
#[error("{0}")]
pub struct MigrationError(String);

type Result<T> = std::result::Result<T, MigrationError>;
