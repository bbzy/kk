use std::io;

use jj_lib::commit::Commit;
use jj_lib::object_id::ObjectId as _;
use jj_lib::repo::Repo as _;
use tokio::sync::mpsc;

use super::Query;
use super::Revision;
use super::stream::Batch;
use crate::cli_util::CommandHelper;
use crate::command_error::CommandError;
use crate::commands::log::LogArgs;
use crate::commands::log::render_log;
use crate::tui::repository::RepositorySnapshot;
use crate::ui::Ui;

pub(crate) struct Pages {
    pub size: usize,
    pub viewport: usize,
    pub control: mpsc::Receiver<()>,
    pub output: mpsc::Sender<Event>,
}

pub(crate) enum Event {
    Batch(Batch, bool),
    Warning(String),
    Reload,
}

impl Pages {
    async fn publish(
        &mut self,
        warnings: &crate::ui::OutputBuffer,
        rows: Vec<Revision>,
        has_more: bool,
        fill_page: bool,
    ) -> Result<(), CommandError> {
        let diagnostics = warnings.take();
        if !diagnostics.is_empty() {
            self.output
                .send(Event::Warning(
                    String::from_utf8_lossy(&diagnostics).into_owned(),
                ))
                .await
                .map_err(|_| cancelled())?;
        }

        self.output
            .send(Event::Batch(Batch { rows, has_more }, fill_page))
            .await
            .map_err(|_| cancelled())?;
        Ok(())
    }
}

fn cancelled() -> CommandError {
    io::Error::new(io::ErrorKind::Interrupted, "History query cancelled").into()
}

pub(in crate::tui) async fn render(
    command: &CommandHelper,
    snapshot: &RepositorySnapshot,
    mut guards: Vec<std::fs::File>,
    query: Query,
    mut pages: Pages,
    warnings: crate::ui::OutputBuffer,
) -> Result<String, CommandError> {
    let helper = &snapshot.workspace;
    let bytes = crate::ui::OutputBuffer::default();
    let mut ui = Ui::for_tui(helper.settings().config(), bytes.clone(), warnings.clone())?;
    let change = helper.parse_commit_template(
        &ui,
        r#"change_id.shortest() ++ if(divergent, "/" ++ change_offset)"#,
    )?;
    let short_commit = helper.parse_commit_template(&ui, "commit_id.shortest()")?;
    let wc = helper
        .repo()
        .view()
        .get_wc_commit_id(helper.workspace_name());
    let args = LogArgs::history(query.revset, query.limit, query.template);
    let mut rows = Vec::new();
    let mut lines = 0;
    let mut page_rows = 0;
    let mut first_screen = true;
    render_log(&mut ui, helper, &args, async |commit: Commit, indent| {
        if rows.len() % 32 == 31 {
            tokio::task::yield_now().await;
        }
        if pages.control.is_closed() {
            return Err(cancelled());
        }
        // One node of lookahead distinguishes an exact page boundary from EOF.
        // Pause *before* computing the next batch. The UI may never request it.
        if page_rows == pages.size || (first_screen && lines >= pages.viewport) {
            let fill_page = page_rows < pages.size;
            guards.clear();
            pages
                .publish(&warnings, std::mem::take(&mut rows), true, fill_page)
                .await?;
            pages.control.recv().await.ok_or_else(cancelled)?;
            let Some(resumed) = snapshot.resume(command)? else {
                pages
                    .output
                    .send(Event::Reload)
                    .await
                    .map_err(|_| cancelled())?;
                return Err(cancelled());
            };

            guards = resumed;
            first_screen = false;
            if !fill_page {
                page_rows = 0;
            }
        }
        let change_id = String::from_utf8_lossy(&change.format_plain_text(&commit)).into_owned();
        let mut full_change = commit.change_id().reverse_hex();
        if let Some((_, offset)) = change_id.split_once('/') {
            full_change.push('/');
            full_change.push_str(offset);
        }
        let targets = helper.repo().resolve_change_id(commit.change_id()).await?;
        let node_lines = super::stream::node_lines(&bytes.take());
        lines += node_lines.len().max(1);
        page_rows += 1;
        rows.push(Revision {
            change_id,
            commit_id: String::from_utf8_lossy(&short_commit.format_plain_text(&commit))
                .into_owned(),
            identity: Some((full_change, commit.id().hex())),
            working_copy: wc == Some(commit.id()),
            hidden: targets.is_none_or(|targets| !targets.has_visible(commit.id())),
            indent,
            lines: node_lines,
        });
        Ok(())
    })
    .await?;
    drop(guards);
    pages.publish(&warnings, rows, false, false).await?;
    Ok(String::new())
}
