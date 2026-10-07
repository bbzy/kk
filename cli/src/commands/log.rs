// Copyright 2020 The Jujutsu Authors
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

use std::cmp::min;
use std::rc::Rc;

use clap_complete::ArgValueCandidates;
use clap_complete::ArgValueCompleter;
use futures::StreamExt as _;
use futures::TryStreamExt as _;
use futures::stream;
use futures::stream::LocalBoxStream;
use itertools::Itertools as _;
use jj_lib::backend::COMMIT_METADATA_PREFETCH_BATCH_SIZE;
use jj_lib::backend::CommitId;
use jj_lib::commit::Commit;
use jj_lib::config::ConfigGetResultExt as _;
use jj_lib::graph::GraphEdge;
use jj_lib::graph::GraphEdgeType;
use jj_lib::graph::TopoGroupedGraph;
use jj_lib::graph::reverse_graph;
use jj_lib::repo::Repo as _;
use jj_lib::revset::Revset;
use jj_lib::revset::RevsetEvaluationError;
use jj_lib::revset::RevsetExpression;
use jj_lib::revset::RevsetFilterPredicate;
use jj_lib::revset::RevsetStreamExt as _;
use tracing::instrument;

use crate::cli_util::CommandHelper;
use crate::cli_util::LogContentFormat;
use crate::cli_util::RevisionArg;
use crate::cli_util::check_json_word_wrap_mangling;
use crate::cli_util::WorkspaceCommandHelper;
use crate::cli_util::format_template;
use crate::command_error::CommandError;
use crate::complete;
use crate::diff_util::DiffFormatArgs;
use crate::formatter::Formatter;
use crate::formatter::FormatterExt as _;
use crate::graphlog::GraphStyle;
use crate::graphlog::get_graphlog_with_term_padding;
use crate::revset_util::UserRevsetEvaluationError;
use crate::templater::TemplateRenderer;
use crate::ui::Ui;

/// Show revision history
///
/// Renders a graphical view of the project's history, ordered with children
/// before parents. By default, the output only includes mutable revisions,
/// along with some additional revisions for context. Use `kk log -r ::` to see
/// all revisions. See [`kk help -k revsets`][revsets] for information about the
/// syntax.
///
/// [revsets]: https://docs.jj-vcs.dev/latest/revsets/
///
/// Spans of revisions that are not included in the graph by `--revision` are
/// rendered as a synthetic node labeled "(elided revisions)".
///
/// The working-copy commit is indicated by a `@` symbol in the graph.
/// [Immutable revisions] have a `◆` symbol. Other commits have a `○` symbol.
/// All of these symbols can be [customized][log node style].
///
/// [Immutable revisions]:
///     https://docs.jj-vcs.dev/latest/config/#set-of-immutable-commits
///
/// [log node style]:
///     https://docs.jj-vcs.dev/latest/config/#node-style
#[derive(clap::Args, Clone, Debug, Default)]
pub(crate) struct LogArgs {
    /// Which revisions to show
    ///
    /// If no paths nor revisions are specified, this defaults to the
    /// `revsets.log` setting.
    #[arg(long = "revision", short, value_name = "REVSETS", alias = "revisions")]
    #[arg(add = ArgValueCompleter::new(complete::revset_expression_all))]
    revisions: Vec<RevisionArg>,

    /// Show revisions modifying the given paths
    #[arg(value_name = "FILESETS", value_hint = clap::ValueHint::AnyPath)]
    #[arg(add = ArgValueCompleter::new(complete::log_files))]
    paths: Vec<String>,

    /// Limit number of revisions to show
    ///
    /// Applied after revisions are filtered and reordered topologically, but
    /// before being reversed.
    #[arg(long, short = 'n')]
    limit: Option<usize>,

    /// Show revisions in the opposite order (older revisions first)
    #[arg(long)]
    reversed: bool,

    /// Show a flat list of revisions instead of a graph
    #[arg(long, short = 'G')]
    no_graph: bool,

    /// Render each revision using the given template
    ///
    /// Run `kk log -T` to list the built-in templates.
    ///
    /// For shareable bug reports, use `kk log -T builtin_log_redacted`.
    ///
    /// All 0-argument methods of the [`Commit` type][Commit] are available as
    /// keywords in the template expression. See
    /// [`kk help -k templates`][templates] for more information.
    ///
    /// If not specified, this defaults to the `templates.log` setting.
    ///
    /// [Commit]: https://docs.jj-vcs.dev/latest/templates/#commit-type
    ///
    /// [templates]: https://docs.jj-vcs.dev/latest/templates/
    #[arg(long, short = 'T')]
    #[arg(add = ArgValueCandidates::new(complete::template_aliases))]
    template: Option<String>,

    /// Show patch
    #[arg(long, short = 'p')]
    patch: bool,

    /// Print the number of commits instead of showing them
    #[arg(long, conflicts_with_all = ["DiffFormatArgs", "no_graph", "patch", "reversed", "template"])]
    count: bool,

    #[arg(skip)]
    omit_empty_term_padding: bool,

    #[command(flatten)]
    diff_format: DiffFormatArgs,
}

impl LogArgs {
    pub(crate) fn history(revset: String, limit: usize, template: String) -> Self {
        Self {
            revisions: (!revset.is_empty())
                .then(|| RevisionArg::from(revset))
                .into_iter()
                .collect(),
            omit_empty_term_padding: true,
            limit: (limit != 0).then_some(limit),
            template: Some(template),
            ..Self::default()
        }
    }
}

#[instrument(skip_all)]
pub(crate) async fn cmd_log(
    ui: &mut Ui,
    command: &CommandHelper,
    args: &LogArgs,
) -> Result<(), CommandError> {
    let workspace_command = command.workspace_helper(ui).await?;
    command.finish_workspace_read_preparation()?;
    render_log(ui, &workspace_command, args, async |_, _| Ok(())).await
}

/// A graph consumer can collect the rendered bytes for each commit, including its
/// synthetic nodes, and apply backpressure before the traversal advances.
pub(crate) async fn render_log(
    ui: &mut Ui,
    workspace_command: &WorkspaceCommandHelper,
    args: &LogArgs,
    mut node_finished: impl AsyncFnMut(Commit, usize) -> Result<(), CommandError>,
) -> Result<(), CommandError> {
    let settings = workspace_command.settings();

    let fileset_expression = workspace_command.parse_file_patterns(ui, &args.paths)?;
    let revset_expression = {
        // only use default revset if neither revset nor path are specified
        let mut expression = if args.revisions.is_empty() && args.paths.is_empty() {
            let revset_string = settings.get_string("revsets.log")?;
            workspace_command.parse_revset(ui, &RevisionArg::from(revset_string))?
        } else if !args.revisions.is_empty() {
            workspace_command.parse_union_revsets(ui, &args.revisions)?
        } else {
            // a path was specified so we use all() and add path filter later
            workspace_command.attach_revset_evaluator(RevsetExpression::all())
        };
        if !args.paths.is_empty() {
            // Beware that args.paths = ["root:."] is not identical to []. The
            // former will filter out empty commits.
            let predicate = RevsetFilterPredicate::File(fileset_expression.clone());
            expression.intersect_with(&RevsetExpression::filter(predicate));
        }
        expression
    };

    let same_prefix_scope = args.revisions.is_empty()
        && args.paths.is_empty()
        && settings
            .get_string("revsets.short-prefixes")
            .optional()?
            .is_none();
    let template_string = match &args.template {
        Some(value) => Ok(value.clone()),
        None => settings.get_string("templates.log"),
    };
    // An independent template using shortest() can populate the prefix index
    // before single-ID lookups scatter reads over the same pages. Defer errors
    // until after revision resolution, and keep the shared query lazy.
    let prepared_template = if !args.count
        && !same_prefix_scope
        && let Ok(text) = &template_string
    {
        Some(workspace_command.parse_commit_template(ui, text))
    } else {
        None
    };
    let (revset, prefetch_metadata, shared_query) = {
        let resolved = revset_expression
            .resolve_revset().await
            .map_err(UserRevsetEvaluationError::Resolution)?;
        let prefetch = !args.count
            && workspace_command
                .repo()
                .store()
                .backend()
                .supports_commit_metadata_prefetch()
            && resolved.is_index_only();
        let shared_query = !args.count && resolved.is_index_only();
        // Summary-template validation may have already enumerated this scope
        // while constructing the workspace helper. Reuse that completed result.
        let cached_ids = (shared_query && same_prefix_scope)
            .then(|| workspace_command.id_prefix_context().cached_commit_ids())
            .flatten();
        let mut revset = match cached_ids {
            Some(ids) => resolved.evaluate_from_commit_ids(ids),
            None => resolved.evaluate(),
        }
        .map_err(UserRevsetEvaluationError::Evaluation)?;
        if shared_query {
            revset.enable_result_cache();
        }

        (Rc::<dyn Revset>::from(revset), prefetch, shared_query)
    };

    if args.count {
        let (lower, upper) = revset.count_estimate().await?;
        let limit = args.limit.unwrap_or(usize::MAX);
        let count = if limit <= lower {
            limit
        } else if upper == Some(lower) {
            min(lower, limit)
        } else {
            revset
                .stream()
                .take(limit)
                .try_fold(0, |count, _| async move { Ok(count + 1) })
                .await?
        };
        let mut formatter = ui.stdout_formatter();
        writeln!(formatter, "{count}")?;
        return Ok(());
    }

    let repo = workspace_command.repo();
    let matcher = fileset_expression.to_matcher();

    let mut prio_revset = {
        let text = settings.get_string("revsets.log-graph-prioritize")?;
        workspace_command.parse_revset(ui, &RevisionArg::from(text))?
    };

    let store = repo.store();
    let diff_renderer = workspace_command.diff_renderer_for_log(&args.diff_format, args.patch)?;
    let graph_style = GraphStyle::from_settings(settings)?;

    let use_elided_nodes = settings.get_bool("ui.log-synthetic-elided-nodes")?;
    let with_content_format = LogContentFormat::new(ui, settings)?;

    let shared_prefix_context = if shared_query && same_prefix_scope {
        Some(workspace_command.env().new_id_prefix_context())
    } else {
        None
    };
    let template: TemplateRenderer<Commit>;
    let node_template: TemplateRenderer<Option<Commit>>;
    {
        let language = match &shared_prefix_context {
            Some(context) => workspace_command
                .env()
                .commit_template_language(repo.as_ref(), context)
                .with_id_prefix_revset(revset.as_ref()),
            None => workspace_command.commit_template_language(),
        };
        let template_string = template_string?;
        template = match prepared_template {
            Some(result) => result?,
            None => workspace_command.parse_template(ui, &language, &template_string)?,
        }
        .labeled(["log", "commit"]);
        node_template = workspace_command
            .parse_template(ui, &language, &settings.get_string("templates.log_node")?)?
            .labeled(["log", "commit", "node"]);
        if with_content_format.word_wrap() {
            check_json_word_wrap_mangling(ui, workspace_command.env(), &template_string)?;
        }
    }

    let mut unmatched_explicit_paths = fileset_expression.explicit_paths().collect_vec();
    let mut update_unmatched_explicit_paths = async |commit: &Commit| -> Result<(), CommandError> {
        if unmatched_explicit_paths.is_empty() {
            return Ok(());
        }
        let tree = &commit.tree();
        unmatched_explicit_paths = stream::iter(unmatched_explicit_paths.iter().copied())
            .filter_map(|path| async move {
                tree.path_value(path)
                    .await
                    .map(|value| value.is_absent().then_some(path))
                    .transpose()
            })
            .try_collect()
            .await?;
        Ok(())
    };

    ui.request_pager();
    let ui = &*ui;
    let mut render = async |formatter: &mut dyn Formatter| -> Result<(), CommandError> {
        if !args.no_graph {
            let mut graph = get_graphlog_with_term_padding(
                ui,
                graph_style,
                formatter,
                args.omit_empty_term_padding,
            );
            let stream: LocalBoxStream<_> = {
                let mut topo_order = TopoGroupedGraph::new(revset.stream_graph(), |id| id);

                let shared_prio_stream = if shared_query {
                    let (expression, _) = prio_revset
                        .resolve_revset().await
                        .map_err(UserRevsetEvaluationError::Resolution)?
                        .into_inner();
                    // Enumerating broad expressions such as all() before
                    // intersecting them could do substantially more work.
                    if matches!(
                        expression.as_ref(),
                        RevsetExpression::Commits(_) | RevsetExpression::None
                    ) {
                        Some(prio_revset.evaluate_to_commit_ids().await?)
                    } else {
                        None
                    }
                } else {
                    None
                };
                let contains = shared_prio_stream.as_ref().map(|_| revset.containing_fn());
                let mut prio_stream = match shared_prio_stream {
                    Some(stream) => stream,
                    None => {
                        // Keep predicate pushdown and error behavior for custom
                        // filters. The query's visibility must remain independent
                        // of references introduced by the priority expression.
                        let query_expr = revset_expression
                            .expression()
                            .within_visibility(repo.as_ref());
                        prio_revset.intersect_with(&query_expr);
                        prio_revset.evaluate_to_commit_ids().await?
                    }
                };
                while let Some(prio) = prio_stream.try_next().await? {
                    if let Some(contains) = &contains
                        && !contains(&prio).await?
                    {
                        continue;
                    }

                    topo_order.prioritize_branch(prio);
                }
                let forward_stream = topo_order.stream();

                // The input to TopoGroupedGraph shouldn't be truncated because the prioritized
                // commit must exist in the input set.
                let forward_stream = forward_stream.take(args.limit.unwrap_or(usize::MAX));
                if args.reversed {
                    let nodes: Vec<_> = forward_stream.collect().await;
                    let nodes = reverse_graph(nodes.into_iter(), |id: &CommitId| id)?;
                    stream::iter(nodes.into_iter().map(Ok)).boxed_local()
                } else {
                    forward_stream.boxed_local()
                }
            };
            let stream = if prefetch_metadata {
                stream
                    .ready_chunks(COMMIT_METADATA_PREFETCH_BATCH_SIZE)
                    .flat_map(|chunk| {
                        let ids = chunk
                            .iter()
                            .filter_map(|result| result.as_ref().ok().map(|(id, _)| id.clone()))
                            .collect::<Vec<_>>();
                        store.prefetch_commit_metadata(&ids);
                        stream::iter(chunk)
                    })
                    .left_stream()
            } else {
                stream.right_stream()
            };
            let mut stream = stream
                .map(async |result| {
                    let (commit_id, edges) = result?;
                    let commit = store.get_commit_async(&commit_id).await?;
                    Ok::<_, CommandError>((commit, edges))
                })
                .buffered(store.concurrency());
            while let Some((commit, edges)) = stream.try_next().await? {
                // The graph is keyed by (CommitId, is_synthetic)
                let mut graphlog_edges = vec![];
                // TODO: Should we update revset.stream_graph() to yield a `has_missing` flag
                // instead of all the missing edges since we don't care about
                // where they point here anyway?
                let mut missing_edge_id = None;
                let mut elided_targets = vec![];
                for edge in edges {
                    match edge.edge_type {
                        GraphEdgeType::Missing => {
                            missing_edge_id = Some(edge.target);
                        }
                        GraphEdgeType::Direct => {
                            graphlog_edges.push(GraphEdge::direct((edge.target, false)));
                        }
                        GraphEdgeType::Indirect => {
                            if use_elided_nodes {
                                elided_targets.push(edge.target.clone());
                                graphlog_edges.push(GraphEdge::direct((edge.target, true)));
                            } else {
                                graphlog_edges.push(GraphEdge::indirect((edge.target, false)));
                            }
                        }
                    }
                }
                if let Some(missing_edge_id) = missing_edge_id {
                    graphlog_edges.push(GraphEdge::missing((missing_edge_id, false)));
                }
                let mut buffer = vec![];
                let key = (commit.id().clone(), false);
                for parent in commit.missing_parent_ids()? {
                    if args.reversed {
                        graph.add_node(
                            &(parent, true),
                            &[GraphEdge::direct(key.clone())],
                            &|formatter| write!(formatter, "~"),
                            "",
                        )?;
                    } else {
                        graphlog_edges.push(GraphEdge::missing((parent, false)));
                    }
                }
                update_unmatched_explicit_paths(&commit).await?;
                let width = graph.width(&key, &graphlog_edges);
                let within_graph = with_content_format.sub_width(width);
                within_graph
                    .write(ui.new_formatter(&mut buffer).as_mut(), async |formatter| {
                        template.format(&commit, formatter)
                    })
                    .await?;
                if let Some(renderer) = &diff_renderer {
                    let mut formatter = ui.new_formatter(&mut buffer);
                    renderer
                        .show_patch(
                            ui,
                            formatter.as_mut(),
                            &commit,
                            matcher.as_ref(),
                            within_graph.width(),
                        )
                        .await?;
                }

                let commit = Some(commit);
                graph.add_node(
                    &key,
                    &graphlog_edges,
                    &|formatter| node_template.format(&commit, formatter),
                    &String::from_utf8_lossy(&buffer),
                )?;

                for elided_target in elided_targets {
                    let elided_key = (elided_target, true);
                    let real_key = (elided_key.0.clone(), false);
                    let edges = [GraphEdge::direct(real_key)];
                    let mut buffer = vec![];
                    let within_graph =
                        with_content_format.sub_width(graph.width(&elided_key, &edges));
                    within_graph
                        .write(ui.new_formatter(&mut buffer).as_mut(), async |formatter| {
                            writeln!(formatter.labeled("elided"), "(elided revisions)")
                        })
                        .await?;
                    graph.add_node(
                        &elided_key,
                        &edges,
                        &|formatter| node_template.format(&None, formatter),
                        &String::from_utf8_lossy(&buffer),
                    )?;
                }
                node_finished(commit.unwrap(), width).await?;
            }
        } else {
            let id_stream: LocalBoxStream<Result<CommitId, RevsetEvaluationError>> = {
                let forward_stream = revset.stream().take(args.limit.unwrap_or(usize::MAX));
                if args.reversed {
                    let entries: Vec<_> = forward_stream.try_collect().await?;
                    stream::iter(entries.into_iter().rev().map(Ok)).boxed_local()
                } else {
                    forward_stream.boxed_local()
                }
            };
            let id_stream = if prefetch_metadata {
                id_stream
                    .ready_chunks(COMMIT_METADATA_PREFETCH_BATCH_SIZE)
                    .flat_map(|chunk| {
                        let ids = chunk
                            .iter()
                            .filter_map(|result| result.as_ref().ok())
                            .cloned()
                            .collect::<Vec<_>>();
                        store.prefetch_commit_metadata(&ids);
                        stream::iter(chunk)
                    })
                    .left_stream()
            } else {
                id_stream.right_stream()
            };
            let mut commit_stream = id_stream.commits(store);
            while let Some(commit) = commit_stream.try_next().await? {
                update_unmatched_explicit_paths(&commit).await?;
                with_content_format
                    .write(formatter, async |formatter| {
                        template.format(&commit, formatter)
                    })
                    .await?;
                if let Some(renderer) = &diff_renderer {
                    let width = ui.term_width();
                    renderer
                        .show_patch(ui, formatter, &commit, matcher.as_ref(), width)
                        .await?;
                }
            }
        }

        Ok(())
    };
    if diff_renderer.is_some() {
        render(ui.stdout_formatter().as_mut()).await?;
    } else {
        ui.with_buffered_stdout_formatter(render).await?;
    }

    if !unmatched_explicit_paths.is_empty() {
        let ui_paths = unmatched_explicit_paths
            .iter()
            .map(|&path| workspace_command.format_file_path(path))
            .join(", ");
        writeln!(
            ui.warning_default(),
            "No matching entries for paths: {ui_paths}"
        )?;
    }

    // Check to see if the user might have specified a path when they intended
    // to specify a revset.
    if let ([], [only_path]) = (args.revisions.as_slice(), args.paths.as_slice()) {
        if only_path == "." && workspace_command.parse_file_path(only_path)?.is_root() {
            // For users of e.g. Mercurial, where `.` indicates the current commit.
            writeln!(
                ui.warning_default(),
                "The argument {only_path:?} is being interpreted as a fileset expression, but \
                 this is often not useful because all non-empty commits touch '.'. If you meant \
                 to show the working copy commit, pass -r '@' instead."
            )?;
        } else if revset.is_empty().await?
            && workspace_command
                .parse_revset(ui, &RevisionArg::from(only_path.to_owned()))
                .is_ok()
        {
            writeln!(
                ui.warning_default(),
                "The argument {only_path:?} is being interpreted as a fileset expression. To \
                 specify a revset, pass -r {only_path:?} instead."
            )?;
        }
    }

    Ok(())
}
