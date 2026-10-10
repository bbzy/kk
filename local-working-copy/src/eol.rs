// Copyright 2025 The Jujutsu Authors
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

use bstr::ByteSlice as _;
use futures::AsyncRead;
use futures::AsyncReadExt as _;
use futures::io::Cursor;
use jj_config::config::ConfigGetError;
use jj_config::settings::UserSettings;

fn is_binary(bytes: &[u8]) -> bool {
    // Preserve the inherited binary probe for explicit legacy modes. Git mode
    // uses this only to find definitive binary prefixes, then checks full stats.
    let mut bytes = bytes.iter().peekable();
    while let Some(byte) = bytes.next() {
        match *byte {
            b'\0' => return true,
            b'\r' if bytes.peek() != Some(&&b'\n') => {
                return true;
            }
            _ => {}
        }
    }
    false
}

#[derive(Clone)]
pub(crate) struct TargetEolStrategy {
    eol_conversion_mode: EolConversionMode,
}

impl TargetEolStrategy {
    pub(crate) fn new(eol_conversion_mode: EolConversionMode) -> Self {
        Self {
            eol_conversion_mode,
        }
    }

    #[cfg(feature = "git")]
    pub(crate) fn mode(&self) -> EolConversionMode {
        self.eol_conversion_mode
    }

    pub(crate) fn legacy_policy(&self) -> u32 {
        match self.eol_conversion_mode {
            EolConversionMode::None => 1,
            EolConversionMode::Input => 2,
            EolConversionMode::InputOutput => 3,
            EolConversionMode::Git => 4,
        }
    }

    /// The limit to probe for whether the file is binary is 8KB.
    /// All files strictly smaller than the limit are always
    /// evaluated correctly and in full.
    /// Files larger than the limit - or with ambiguous content at the limit -
    /// are potentially misclassified.
    const PROBE_LIMIT: u64 = 8 << 10;

    /// Peek into the first [`TargetEolStrategy::PROBE_LIMIT`] bytes of content
    /// to determine if it is binary data.
    ///
    /// Peeked data is stored in `peek`.
    async fn probe_for_binary(
        mut contents: impl AsyncRead + Unpin,
        peek: &mut Vec<u8>,
    ) -> Result<bool, std::io::Error> {
        (&mut contents)
            .take(Self::PROBE_LIMIT)
            .read_to_end(peek)
            .await?;

        // The probe limit may have sliced a CRLF sequence, which would cause
        // misclassification as binary.
        let slice_to_check = if peek.get(Self::PROBE_LIMIT as usize - 1) == Some(&b'\r') {
            &peek[0..Self::PROBE_LIMIT as usize - 1]
        } else {
            peek
        };

        Ok(is_binary(slice_to_check))
    }

    pub(crate) async fn convert_eol_for_snapshot<'a>(
        &self,
        mut contents: impl AsyncRead + Send + Unpin + 'a,
    ) -> Result<Box<dyn AsyncRead + Send + Unpin + 'a>, std::io::Error> {
        match self.eol_conversion_mode {
            EolConversionMode::None | EolConversionMode::Git => Ok(Box::new(contents)),
            EolConversionMode::Input | EolConversionMode::InputOutput => {
                let mut peek = vec![];
                let target_eol = if Self::probe_for_binary(&mut contents, &mut peek).await? {
                    TargetEol::PassThrough
                } else {
                    TargetEol::Lf
                };
                let peek = Cursor::new(peek);
                let contents = peek.chain(contents);
                convert_eol(contents, target_eol).await
            }
        }
    }

    pub(crate) async fn convert_eol_for_update<'a>(
        &self,
        mut contents: impl AsyncRead + Send + Unpin + 'a,
    ) -> Result<Box<dyn AsyncRead + Send + Unpin + 'a>, std::io::Error> {
        match self.eol_conversion_mode {
            EolConversionMode::None | EolConversionMode::Git | EolConversionMode::Input => {
                Ok(Box::new(contents))
            }
            EolConversionMode::InputOutput => {
                let mut peek = vec![];
                let target_eol = if Self::probe_for_binary(&mut contents, &mut peek).await? {
                    TargetEol::PassThrough
                } else {
                    TargetEol::Crlf
                };
                let peek = Cursor::new(peek);
                let contents = peek.chain(contents);
                convert_eol(contents, target_eol).await
            }
        }
    }
}

/// Configuring auto-converting CRLF line endings into LF when you add a file to
/// the backend, and vice versa when it checks out code onto your filesystem.
#[derive(Debug, PartialEq, Eq, Copy, Clone, serde::Deserialize)]
#[serde(rename_all(deserialize = "kebab-case"))]
pub enum EolConversionMode {
    /// Do not perform EOL conversion.
    None,
    /// Follow Git configuration and per-path text/eol attributes.
    Git,
    /// Only perform the CRLF to LF EOL conversion when writing to the backend
    /// store from the file system.
    Input,
    /// Perform CRLF to LF EOL conversion when writing to the backend store from
    /// the file system and LF to CRLF EOL conversion when writing to the file
    /// system from the backend store.
    InputOutput,
}

impl EolConversionMode {
    /// Try to create the [`EolConversionMode`] based on the
    /// `working-copy.eol-conversion` setting in the [`UserSettings`].
    pub fn try_from_settings(user_settings: &UserSettings) -> Result<Self, ConfigGetError> {
        user_settings.get("working-copy.eol-conversion")
    }
}

#[cfg(feature = "git")]
#[derive(Clone, Copy)]
pub(crate) struct GitEolPolicy {
    digest: gix::filter::plumbing::eol::AttributesDigest,
    config: gix::filter::plumbing::eol::Configuration,
}

#[cfg(feature = "git")]
impl GitEolPolicy {
    pub(crate) fn new(
        attributes: jj_git_backend::git_attributes::PathAttributes,
        config: gix::filter::plumbing::eol::Configuration,
    ) -> Self {
        Self {
            digest: attributes.digest(config),
            config,
        }
    }

    pub(crate) fn cache_key(self) -> u32 {
        use gix::filter::plumbing::eol::AttributesDigest as Digest;
        use gix::filter::plumbing::eol::Mode;
        let digest = match self.digest {
            Digest::Binary => 0,
            Digest::Text => 1,
            Digest::TextInput => 2,
            Digest::TextCrlf => 3,
            Digest::TextAuto => 4,
            Digest::TextAutoInput => 5,
            Digest::TextAutoCrlf => 6,
        };
        let output = u32::from(self.digest.to_eol(self.config) == Some(Mode::CrLf));
        0x100 | digest | (output << 4)
    }

    pub(crate) async fn clean<'a>(
        self,
        mut input: impl AsyncRead + Send + Unpin + 'a,
        tree: &jj_core::merged_tree::MergedTree,
        path: &jj_core::repo_path::RepoPath,
    ) -> Result<Box<dyn AsyncRead + Send + Unpin + 'a>, std::io::Error> {
        use gix::filter::plumbing::eol;
        if self.digest == eol::AttributesDigest::Binary {
            return Ok(Box::new(input));
        }

        let mut contents = Vec::new();
        if self.digest.is_auto_text() {
            // A NUL or lone CR is definitive for Git's binary detector. Keep
            // large binary files streaming when the prefix already proves it.
            let binary = TargetEolStrategy::probe_for_binary(&mut input, &mut contents).await?;
            if binary {
                return Ok(Box::new(Cursor::new(contents).chain(input)));
            }
        }
        input.read_to_end(&mut contents).await?;
        if contents.find(b"\r\n").is_none() {
            return Ok(Box::new(Cursor::new(contents)));
        }

        let mut previous = None;
        if self.digest.is_auto_text() {
            let value = tree.path_value(path).await.map_err(std::io::Error::other)?;
            let value = value.as_normal().or_else(|| value.adds().flatten().next());
            if let Some(jj_core::backend::TreeValue::File { id, .. }) = value {
                use jj_core::object_id::ObjectId as _;
                previous = Some(
                    gix::ObjectId::from_hex(id.hex().as_bytes()).map_err(std::io::Error::other)?,
                );
            }
        }
        let repo = tree.store().backend_impl::<jj_git_backend::git_backend::GitBackend>()
            .ok_or_else(|| std::io::Error::other("Git line-ending conversion requires a Git backend"))?
            .git_repo();
        let mut output = Vec::new();
        let mut index_object = |buf: &mut Vec<u8>| {
            let Some(id) = previous else {
                return Ok(None);
            };
            // Gitoxide invokes this only after classifying the input as text.
            let mut blob = repo
                .find_blob(id)
                .map_err(|err| gix::error::Exn::new(err).erased())?;
            if blob.data.find_byte(b'\r').is_none() {
                // LF-only blobs never prevent normalization. Release the old
                // buffer before allocating the normalized result, instead of
                // returning it to Gitoxide's reuse pool on Blob::drop().
                drop(blob.take_data());
                return Ok(None);
            }
            *buf = blob.take_data();
            // Avoid geometric growth when the new text is slightly larger
            // than the old blob and Gitoxide reuses this buffer for output.
            buf.try_reserve_exact(contents.len().saturating_sub(buf.len()))
                .map_err(|err| gix::error::Exn::new(err).erased())?;
            Ok(Some(()))
        };
        let changed = eol::convert_to_git(
            &contents,
            self.digest,
            &mut output,
            &mut index_object,
            eol::convert_to_git::Options {
                round_trip_check: None,
                config: self.config,
            },
        )
        .map_err(std::io::Error::other)?;
        Ok(Box::new(Cursor::new(if changed {
            output
        } else {
            contents
        })))
    }

    pub(crate) async fn smudge<'a>(
        self,
        mut input: impl AsyncRead + Send + Unpin + 'a,
    ) -> Result<Box<dyn AsyncRead + Send + Unpin + 'a>, std::io::Error> {
        use gix::filter::plumbing::eol;
        if self.digest.to_eol(self.config) != Some(eol::Mode::CrLf) {
            return Ok(Box::new(input));
        }

        let mut contents = Vec::new();
        if self.digest.is_auto_text() {
            let binary = TargetEolStrategy::probe_for_binary(&mut input, &mut contents).await?;
            if binary {
                return Ok(Box::new(Cursor::new(contents).chain(input)));
            }
        }
        input.read_to_end(&mut contents).await?;
        let mut output = Vec::new();
        let changed = eol::convert_to_worktree(&contents, self.digest, &mut output, self.config)
            .map_err(std::io::Error::other)?;
        Ok(Box::new(Cursor::new(if changed {
            output
        } else {
            contents
        })))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TargetEol {
    Lf,
    Crlf,
    PassThrough,
}

async fn convert_eol<'a>(
    mut input: impl AsyncRead + Send + Unpin + 'a,
    target_eol: TargetEol,
) -> Result<Box<dyn AsyncRead + Send + Unpin + 'a>, std::io::Error> {
    let eol = match target_eol {
        TargetEol::PassThrough => {
            return Ok(Box::new(input));
        }
        TargetEol::Lf => b"\n".as_slice(),
        TargetEol::Crlf => b"\r\n".as_slice(),
    };

    let mut contents = vec![];
    input.read_to_end(&mut contents).await?;
    let lines = contents.lines_with_terminator();
    let mut res = Vec::<u8>::with_capacity(contents.len());
    fn trim_last_eol(input: &[u8]) -> Option<&[u8]> {
        input
            .strip_suffix(b"\r\n")
            .or_else(|| input.strip_suffix(b"\n"))
    }
    for line in lines {
        if let Some(line) = trim_last_eol(line) {
            res.extend_from_slice(line);
            // If the line ends with an EOL, we should append the target EOL.
            res.extend_from_slice(eol);
        } else {
            // If the line doesn't end with an EOL, we don't append the EOL. This can happen
            // on the last line.
            res.extend_from_slice(line);
        }
    }
    Ok(Box::new(Cursor::new(res)))
}

#[cfg(test)]
mod tests {
    use std::error::Error;
    use std::pin::Pin;
    use std::task::Poll;

    use test_case::test_case;

    use super::*;

    #[tokio::main(flavor = "current_thread")]
    #[test_case(b"a\n", TargetEol::PassThrough, b"a\n"; "LF text with no EOL conversion")]
    #[test_case(b"a\r\n", TargetEol::PassThrough, b"a\r\n"; "CRLF text with no EOL conversion")]
    #[test_case(b"a", TargetEol::PassThrough, b"a"; "no EOL text with no EOL conversion")]
    #[test_case(b"a\n", TargetEol::Crlf, b"a\r\n"; "LF text with CRLF EOL conversion")]
    #[test_case(b"a\r\n", TargetEol::Crlf, b"a\r\n"; "CRLF text with CRLF EOL conversion")]
    #[test_case(b"a", TargetEol::Crlf, b"a"; "no EOL text with CRLF conversion")]
    #[test_case(b"", TargetEol::Crlf, b""; "empty text with CRLF EOL conversion")]
    #[test_case(b"a\nb", TargetEol::Crlf, b"a\r\nb"; "text ends without EOL with CRLF EOL conversion")]
    #[test_case(b"a\n", TargetEol::Lf, b"a\n"; "LF text with LF EOL conversion")]
    #[test_case(b"a\r\n", TargetEol::Lf, b"a\n"; "CRLF text with LF EOL conversion")]
    #[test_case(b"a", TargetEol::Lf, b"a"; "no EOL text with LF conversion")]
    #[test_case(b"", TargetEol::Lf, b""; "empty text with LF EOL conversion")]
    #[test_case(b"a\r\nb", TargetEol::Lf, b"a\nb"; "text ends without EOL with LF EOL conversion")]
    async fn test_eol_conversion(input: &[u8], target_eol: TargetEol, expected_output: &[u8]) {
        let mut input = input;
        let mut output = vec![];
        convert_eol(&mut input, target_eol)
            .await
            .expect("Failed to call convert_eol")
            .read_to_end(&mut output)
            .await
            .expect("Failed to read from the result");
        assert_eq!(output, expected_output);
    }

    struct ErrorReader(Option<std::io::Error>);

    impl ErrorReader {
        fn new(error: std::io::Error) -> Self {
            Self(Some(error))
        }
    }

    impl AsyncRead for ErrorReader {
        fn poll_read(
            mut self: Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
            _buf: &mut [u8],
        ) -> Poll<std::io::Result<usize>> {
            if let Some(e) = self.0.take() {
                return Poll::Ready(Err(e));
            }
            Poll::Ready(Ok(0))
        }
    }

    #[tokio::main(flavor = "current_thread")]
    #[test_case(TargetEol::PassThrough; "no EOL conversion")]
    #[test_case(TargetEol::Lf; "LF EOL conversion")]
    #[test_case(TargetEol::Crlf; "CRLF EOL conversion")]
    async fn test_eol_convert_eol_read_error(target_eol: TargetEol) {
        let message = "test error";
        let error_reader = ErrorReader::new(std::io::Error::other(message));
        let mut output = vec![];
        // TODO: use TryFutureExt::and_then and async closure after we upgrade to 1.85.0
        // or later.
        let err = match convert_eol(error_reader, target_eol).await {
            Ok(mut reader) => reader.read_to_end(&mut output).await,
            Err(e) => Err(e),
        }
        .expect_err("should fail");
        let has_expected_error_message = (0..)
            .scan(Some(&err as &(dyn Error + 'static)), |err, _| {
                let current_err = err.take()?;
                *err = current_err.source();
                Some(current_err)
            })
            .any(|e| e.to_string() == message);
        assert!(
            has_expected_error_message,
            "should have expected error message: {message}"
        );
    }

    fn test_probe_limit_input_crlf() -> [u8; TargetEolStrategy::PROBE_LIMIT as usize + 1] {
        let mut arr = [b'a'; TargetEolStrategy::PROBE_LIMIT as usize + 1];
        let crlf = b"\r\n";
        arr[100..102].copy_from_slice(crlf);
        arr[500..502].copy_from_slice(crlf);
        arr[1000..1002].copy_from_slice(crlf);
        arr[4090..4092].copy_from_slice(crlf);
        arr[TargetEolStrategy::PROBE_LIMIT as usize - 1
            ..TargetEolStrategy::PROBE_LIMIT as usize + 1]
            .copy_from_slice(crlf);
        arr
    }

    fn test_probe_limit_input_lf() -> Vec<u8> {
        test_probe_limit_input_crlf().replace(b"\r\n", b"\n")
    }

    #[tokio::main(flavor = "current_thread")]
    #[test_case(TargetEolStrategy {
          eol_conversion_mode: EolConversionMode::None,
      }, b"\r\n", b"\r\n"; "none settings")]
    #[test_case(TargetEolStrategy {
          eol_conversion_mode: EolConversionMode::Input,
      }, b"\r\n", b"\n"; "input settings text input")]
    #[test_case(TargetEolStrategy {
          eol_conversion_mode: EolConversionMode::InputOutput,
      }, b"\r\n", b"\n"; "input output settings text input")]
    #[test_case(TargetEolStrategy {
          eol_conversion_mode: EolConversionMode::Input,
      }, b"\0\r\n", b"\0\r\n"; "input settings binary input")]
    #[test_case(TargetEolStrategy {
          eol_conversion_mode: EolConversionMode::InputOutput,
      }, b"\0\r\n", b"\0\r\n"; "input output settings binary input with NUL")]
    #[test_case(TargetEolStrategy {
          eol_conversion_mode: EolConversionMode::InputOutput,
      }, b"\r\r\n", b"\r\r\n"; "input output settings binary input with lone CR")]
    #[test_case(TargetEolStrategy {
          eol_conversion_mode: EolConversionMode::Input,
      }, &[0; 20 << 10], &[0; 20 << 10]; "input settings long binary input")]
    #[test_case(TargetEolStrategy {
          eol_conversion_mode: EolConversionMode::Input,
      }, &test_probe_limit_input_crlf(), &test_probe_limit_input_lf(); "input settings with CRLF on probe boundary")]
    async fn test_eol_strategy_convert_eol_for_snapshot(
        strategy: TargetEolStrategy,
        contents: &[u8],
        expected_output: &[u8],
    ) {
        let mut actual_output = vec![];
        strategy
            .convert_eol_for_snapshot(contents)
            .await
            .unwrap()
            .read_to_end(&mut actual_output)
            .await
            .unwrap();
        assert_eq!(actual_output, expected_output);
    }

    #[tokio::main(flavor = "current_thread")]
    #[test_case(TargetEolStrategy {
          eol_conversion_mode: EolConversionMode::None,
      }, b"\n", b"\n"; "none settings")]
    #[test_case(TargetEolStrategy {
          eol_conversion_mode: EolConversionMode::Input,
      }, b"\n", b"\n"; "input settings")]
    #[test_case(TargetEolStrategy {
          eol_conversion_mode: EolConversionMode::InputOutput,
      }, b"\n", b"\r\n"; "input output settings text input")]
    #[test_case(TargetEolStrategy {
          eol_conversion_mode: EolConversionMode::InputOutput,
      }, b"\0\n", b"\0\n"; "input output settings binary input")]
    #[test_case(TargetEolStrategy {
          eol_conversion_mode: EolConversionMode::Input,
      }, &[0; 20 << 10], &[0; 20 << 10]; "input output settings long binary input")]
    async fn test_eol_strategy_convert_eol_for_update(
        strategy: TargetEolStrategy,
        contents: &[u8],
        expected_output: &[u8],
    ) {
        let mut actual_output = vec![];
        strategy
            .convert_eol_for_update(contents)
            .await
            .unwrap()
            .read_to_end(&mut actual_output)
            .await
            .unwrap();
        assert_eq!(actual_output, expected_output);
    }
}
