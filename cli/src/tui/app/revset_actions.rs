use super::*;

impl App {
    pub(super) fn open_revset(&mut self, clear: bool) {
        let mut completion =
            match revset::Editor::initialize(&self.revset_aliases, self.revset_history.clone()) {
                Ok(completion) => completion,
                Err(error) => {
                    self.flash.error(error);
                    return;
                }
            };
        let value = if clear {
            &self.revisions.revset
        } else {
            self.revset_draft.as_ref().unwrap_or(&self.revisions.revset)
        };
        let mut prompt = Prompt::new(PromptKind::Revset, value);
        completion.edited(value);
        prompt.completion = Some(completion);
        self.set_prompt(Some(prompt));
        for (source, request) in [
            (revset::Source::Bookmarks, bookmarks::list(None, false)),
            (
                revset::Source::Tags,
                Request::new(
                    "tag",
                    [
                        "list",
                        "--template",
                        r#"name ++ "\n""#,
                        "--color",
                        "never",
                        "--ignore-working-copy",
                    ],
                ),
            ),
        ] {
            self.read(
                Read::RevsetSource {
                    generation: self.prompt_generation,
                    source,
                },
                request,
            );
        }
        self.request_revset_remotes();
    }

    pub(super) fn request_revset_remotes(&mut self) {
        let Some(completion) = self
            .prompt
            .as_mut()
            .and_then(|prompt| prompt.completion.as_mut())
        else {
            return;
        };
        if completion.needs_remotes && !completion.remotes_requested {
            completion.remotes_requested = true;
            self.read(
                Read::RevsetSource {
                    generation: self.prompt_generation,
                    source: revset::Source::Remotes,
                },
                Request::new("remote", ["list", "--ignore-working-copy"]),
            );
        }
    }

    pub(super) fn revset_action(&mut self, name: &str, args: &toml::Table) -> bool {
        if !matches!(
            name,
            "revset.autocomplete"
                | "revset.autocomplete_back"
                | "revset.move_up"
                | "revset.move_down"
                | "revset.apply"
        ) {
            return false;
        }
        let Some(prompt) = self
            .prompt
            .as_mut()
            .filter(|prompt| prompt.kind == PromptKind::Revset)
        else {
            return false;
        };
        if name == "revset.apply" {
            if let Some(value) = args
                .get("value")
                .and_then(toml::Value::as_str)
                .filter(|value| !value.is_empty())
            {
                prompt.input.set(value);
                prompt.edited();
            }
            self.validate_revset();
        } else if let Some(completion) = &mut prompt.completion {
            completion.navigate(
                name.ends_with("back") || name.ends_with("up"),
                &mut prompt.input,
            );
            prompt.edit_generation = prompt.edit_generation.wrapping_add(1);
            self.request_revset_remotes();
        }
        true
    }

    pub(super) fn validate_revset(&mut self) {
        let Some(prompt) = self
            .prompt
            .as_ref()
            .filter(|prompt| prompt.kind == PromptKind::Revset)
        else {
            return;
        };
        let value = prompt.input.value();
        let value = if value.trim().is_empty() {
            self.default_revset.clone()
        } else {
            value
        };
        self.read(
            Read::RevsetValidation {
                generation: self.prompt_generation,
                edit: prompt.edit_generation,
                value: value.clone(),
            },
            Request::new("log", ["-r", &value, "-n", "1", "--ignore-working-copy"]),
        );
    }

    pub(super) fn set_revset(&mut self, value: String) {
        let value = if value.trim().is_empty() {
            self.default_revset.clone()
        } else {
            value
        };
        self.set_prompt(None);
        self.revset_draft = Some(value.clone());
        if !value.is_empty() {
            self.revset_history.retain(|entry| entry != &value);
            self.revset_history.insert(0, value.clone());
            self.revset_history.truncate(50);
        }
        self.revisions.revset = value;
        self.dispatcher.reset();
        self.refresh(false);
    }

    pub(super) fn complete_revset(&mut self, kind: Read, result: Result<Vec<u8>, String>) {
        match kind {
            Read::RevsetSource { generation, source } if generation == self.prompt_generation => {
                if let Some(completion) = self
                    .prompt
                    .as_mut()
                    .and_then(|prompt| prompt.completion.as_mut())
                {
                    // Reference sources skip failed reads; an unavailable remote must
                    // not replace the user's partial expression with an error.
                    completion.loaded(
                        source,
                        &result
                            .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
                            .unwrap_or_default(),
                    );
                }
            }
            Read::RevsetValidation {
                generation,
                edit,
                value,
            } if generation == self.prompt_generation
                && self.prompt.as_ref().is_some_and(|prompt| {
                    prompt.kind == PromptKind::Revset && prompt.edit_generation == edit
                }) =>
            {
                match result {
                    Ok(_) => self.set_revset(value),
                    Err(error) => self.flash.error(error),
                }
            }
            _ => {}
        }
    }
}
