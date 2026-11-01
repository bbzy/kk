use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;

use crossterm::event::KeyCode;
use crossterm::event::KeyEvent;
use kk_remote_build::BuildProfile;
use kk_remote_build::HostResources;
use ratatui::layout::Rect;
use ratatui::style::Modifier;
use ratatui::text::Line;
use ratatui::text::Text;

use super::command::Request;
use super::overlay;
use super::overlay::Outcome;
use super::render::Display;
use super::theme::Theme;

#[derive(Debug)]
struct Lifetime(Arc<AtomicBool>);

impl Drop for Lifetime {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

#[derive(Clone, Debug)]
pub struct Dialog {
    pub id: u64,
    pub workspace: PathBuf,
    profiles: Vec<BuildProfile>,
    profile: usize,
    host: usize,
    focus: usize,
    resources: BTreeMap<String, Option<Result<HostResources, String>>>,
    lifetime: Arc<Lifetime>,
}

impl Dialog {
    pub fn new(id: u64, workspace: PathBuf, profiles: Vec<BuildProfile>) -> Self {
        let focus = usize::from(profiles.len() == 1);
        Self {
            id,
            workspace,
            profiles,
            profile: 0,
            host: 0,
            focus,
            resources: BTreeMap::new(),
            lifetime: Arc::new(Lifetime(Arc::new(AtomicBool::new(false)))),
        }
    }

    pub fn unique(&self) -> bool {
        self.profiles.len() == 1 && self.profiles[0].hosts.len() == 1
    }

    pub fn request(&self) -> Request {
        let profile = &self.profiles[self.profile];
        let mut args = Vec::new();
        if let Some(name) = &profile.name {
            args.push(name.clone());
        }

        args.extend(["--host".into(), profile.hosts[self.host].clone()]);
        Request::new("rbuild", args)
    }

    pub fn queries(&mut self) -> Vec<(String, Arc<AtomicBool>)> {
        let hosts = &self.profiles[self.profile].hosts;
        if hosts.len() < 2 {
            return Vec::new();
        }

        let mut queries = Vec::new();
        for host in hosts {
            if !self.resources.contains_key(host) {
                self.resources.insert(host.clone(), None);
                queries.push((host.clone(), self.lifetime.0.clone()));
            }
        }

        queries
    }

    pub fn received(&mut self, host: String, result: Result<HostResources, String>) {
        self.resources.insert(host, Some(result));
    }

    pub fn key(&mut self, key: KeyEvent) -> Outcome {
        match key.code {
            KeyCode::Esc => return Outcome::Close(None),
            KeyCode::Tab | KeyCode::BackTab => {
                if self.profiles.len() > 1 && self.profiles[self.profile].hosts.len() > 1 {
                    self.focus = 1 - self.focus;
                }
            }
            KeyCode::Enter => {
                if self.focus == 1 || self.profiles[self.profile].hosts.len() == 1 {
                    return Outcome::Build(self.request());
                }

                self.focus = 1;
            }
            KeyCode::Up
            | KeyCode::Left
            | KeyCode::Down
            | KeyCode::Right
            | KeyCode::Char('j' | 'k') => {
                let forward = matches!(
                    key.code,
                    KeyCode::Down | KeyCode::Right | KeyCode::Char('j')
                );
                if self.focus == 0 {
                    let previous = self.profile;
                    self.profile = advance(self.profile, self.profiles.len(), forward);
                    if previous != self.profile {
                        self.host = 0;
                    }
                } else if self.focus == 1 {
                    self.host =
                        advance(self.host, self.profiles[self.profile].hosts.len(), forward);
                }
            }
            _ => return Outcome::Unhandled,
        }

        Outcome::Changed
    }

    pub fn render<M: Clone>(&self, display: &mut Display<M>, area: Rect, theme: &Theme) {
        let hosts = &self.profiles[self.profile].hosts;
        let frame = overlay::center(area, 90, hosts.len().min(10) + 7);
        let content = overlay::border(display, area, frame, "rbuild", theme, 150, true);
        let normal = theme.style("rbuild", "picker", "text", false);
        let title = theme.style("rbuild", "picker", "title", false);
        let dimmed = theme.style("rbuild", "picker", "dimmed", false);
        let mut selected = theme
            .selection("rbuild", "picker", "", true)
            .add_modifier(Modifier::BOLD);
        if selected.fg == normal.fg && selected.bg == normal.bg {
            selected = selected.add_modifier(Modifier::REVERSED);
        }
        let profile = self.profiles[self.profile]
            .name
            .as_deref()
            .unwrap_or("defaults");
        let mut lines = vec![
            Line::styled("Remote build · current workspace", title),
            Line::styled(self.workspace.display().to_string(), dimmed),
            Line::default(),
            Line::styled(
                format!(
                    "Profile: < {profile} >  ({}/{})",
                    self.profile + 1,
                    self.profiles.len()
                ),
                if self.focus == 0 { selected } else { normal },
            ),
        ];
        let start = self.host.saturating_sub(9);
        for (index, host) in hosts.iter().enumerate().skip(start).take(10) {
            let status = match self.resources.get(host) {
                Some(Some(Ok(value))) => format!(
                    "CPU {:.0}%  Memory {:.1}/{:.1} GiB",
                    value.cpu_percent,
                    value.memory_used as f64 / 1073741824.0,
                    value.memory_total as f64 / 1073741824.0
                ),
                Some(Some(Err(error))) => format!("unavailable: {error}"),
                Some(None) => "querying…".into(),
                None => String::new(),
            };
            lines.push(Line::styled(
                format!(
                    "Host {} {}  {}",
                    if index == self.host { ">" } else { " " },
                    host,
                    status
                ),
                if self.focus == 1 && index == self.host {
                    selected
                } else {
                    normal
                },
            ));
        }

        lines.push(Line::styled(
            if self.focus == 0 && hosts.len() > 1 {
                "Tab: field · arrows: select · Enter: select host · Esc: cancel"
            } else {
                "Tab: field · arrows: select · Enter: build · Esc: cancel"
            },
            dimmed,
        ));
        let selected_row = if self.focus == 0 {
            3
        } else {
            4 + self.host - start
        };
        let highlight = Rect::new(
            content.x,
            content.y.saturating_add(selected_row as u16),
            content.width,
            1,
        )
        .intersection(content);
        display.fill(highlight, " ", selected, 151);
        display.text(content, Text::from(lines), 152, true);
    }
}

fn advance(index: usize, length: usize, forward: bool) -> usize {
    if forward {
        (index + 1) % length
    } else {
        (index + length - 1) % length
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossterm::event::KeyModifiers;

    fn key(dialog: &mut Dialog, code: KeyCode) -> Outcome {
        dialog.key(KeyEvent::new(code, KeyModifiers::NONE))
    }

    #[test]
    fn profile_switch_queries_only_new_hosts_and_cancellation_is_owned_by_dialog() {
        let mut dialog = Dialog::new(
            1,
            "/workspace".into(),
            vec![
                BuildProfile {
                    name: Some("debug".into()),
                    hosts: vec!["apg".into(), "bpg".into()],
                },
                BuildProfile {
                    name: Some("release".into()),
                    hosts: vec!["bpg".into(), "cpg".into()],
                },
            ],
        );
        assert!(!dialog.unique());
        let queries = dialog.queries();
        assert_eq!(queries.len(), 2);
        assert!(dialog.queries().is_empty());
        dialog.received("bpg".into(), Err("offline".into()));
        key(&mut dialog, KeyCode::Right);
        let additional = dialog.queries();
        assert_eq!(additional.len(), 1);
        assert_eq!(additional[0].0, "cpg");
        assert_eq!(key(&mut dialog, KeyCode::Enter), Outcome::Changed);
        let Outcome::Build(request) = key(&mut dialog, KeyCode::Enter) else {
            panic!("expected build")
        };
        assert_eq!(request.command, "rbuild");
        assert_eq!(request.arguments, ["release", "--host", "bpg"]);
        assert!(!queries[0].1.load(Ordering::Relaxed));
        drop(dialog);
        assert!(queries.iter().all(|(_, flag)| flag.load(Ordering::Relaxed)));
        assert!(additional[0].1.load(Ordering::Relaxed));
    }

    #[test]
    fn single_host_needs_no_probe_and_defaults_add_no_profile_argument() {
        let mut dialog = Dialog::new(
            2,
            "/workspace".into(),
            vec![BuildProfile {
                name: None,
                hosts: vec!["apg".into()],
            }],
        );
        assert!(dialog.unique());
        assert!(dialog.queries().is_empty());
        assert_eq!(dialog.request().arguments, ["--host", "apg"]);
        assert_eq!(key(&mut dialog, KeyCode::Esc), Outcome::Close(None));
    }

    #[test]
    fn confirming_the_last_choice_builds_without_an_extra_step() {
        let mut profiles = Dialog::new(
            1,
            "/workspace".into(),
            vec![
                BuildProfile {
                    name: Some("debug".into()),
                    hosts: vec!["apg".into()],
                },
                BuildProfile {
                    name: Some("release".into()),
                    hosts: vec!["bpg".into()],
                },
            ],
        );
        key(&mut profiles, KeyCode::Tab);
        assert_eq!(profiles.focus, 0);
        key(&mut profiles, KeyCode::Right);
        let Outcome::Build(request) = key(&mut profiles, KeyCode::Enter) else {
            panic!("single host should not require confirmation")
        };
        assert_eq!(request.arguments, ["release", "--host", "bpg"]);

        let mut hosts = Dialog::new(
            2,
            "/workspace".into(),
            vec![BuildProfile {
                name: None,
                hosts: vec!["apg".into(), "bpg".into()],
            }],
        );
        key(&mut hosts, KeyCode::BackTab);
        assert_eq!(hosts.focus, 1);
        key(&mut hosts, KeyCode::Down);
        let Outcome::Build(request) = key(&mut hosts, KeyCode::Enter) else {
            panic!("host confirmation should start the build")
        };
        assert_eq!(request.arguments, ["--host", "bpg"]);
    }

    #[test]
    fn focus_is_colored_and_fills_the_row_in_light_and_dark_themes() {
        use ratatui::buffer::Buffer;
        use ratatui::style::Color;

        fn locate(buffer: &Buffer, needle: &str) -> (u16, u16) {
            for y in 0..buffer.area.height {
                let line = (0..buffer.area.width)
                    .map(|x| buffer[(x, y)].symbol())
                    .collect::<String>();
                if let Some(x) = line.find(needle) {
                    return (x as u16, y);
                }
            }
            panic!("missing {needle}")
        }

        for dark in [false, true] {
            let theme = Theme::parse(include_str!("assets/default.toml"), dark).unwrap();
            let mut dialog = Dialog::new(
                1,
                "/workspace".into(),
                vec![
                    BuildProfile {
                        name: Some("debug".into()),
                        hosts: vec!["apg".into(), "bpg".into()],
                    },
                    BuildProfile {
                        name: Some("release".into()),
                        hosts: vec!["apg".into()],
                    },
                ],
            );
            for focus in [0, 1] {
                let area = Rect::new(0, 0, 100, 24);
                let mut display = Display::<()>::default();
                dialog.render(&mut display, area, &theme);
                let mut buffer = Buffer::empty(area);
                display.render(&mut buffer).unwrap();
                let active = locate(&buffer, if focus == 0 { "Profile:" } else { "Host > apg" });
                assert_eq!(buffer[active].fg, Color::Cyan);
                assert!(buffer[active].modifier.contains(Modifier::BOLD));
                let frame = overlay::center(area, 90, 9);
                assert_eq!(buffer[(frame.right() - 2, active.1)].bg, buffer[active].bg);
                let inactive = locate(&buffer, if focus == 0 { "Host > apg" } else { "Profile:" });
                assert_ne!(buffer[active].bg, buffer[inactive].bg);
                let title = locate(&buffer, "Remote build");
                assert_eq!(buffer[title].fg, Color::Magenta);
                let text = buffer
                    .content
                    .iter()
                    .map(|cell| cell.symbol())
                    .collect::<String>();
                assert!(!text.contains("Start build"));
                key(&mut dialog, KeyCode::Tab);
            }
        }
    }
}
