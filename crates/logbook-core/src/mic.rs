//! Who has a microphone open, from PipeWire's graph: every capture stream
//! (`Stream/Input/Audio`) linked to a source (`Audio/Source...`). A stream
//! that records what the speakers play links to a sink's monitor ports
//! instead, and peak meters set `stream.monitor`; neither counts.

use crate::model::MicUser;
use std::collections::{BTreeMap, HashMap};

/// A node's properties, as the daemon collects them from the registry and
/// the node's info.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Node {
    pub class: String,
    pub name: String,
    pub description: String,
    pub app: String,
    pub binary: String,
    pub pid: Option<u32>,
    pub client: Option<u32>,
    pub monitor: bool,
}

impl Node {
    /// Fills the fields from a property list.
    pub fn from_props<'a>(props: impl IntoIterator<Item = (&'a str, &'a str)>) -> Node {
        let mut n = Node::default();
        n.apply(props);
        n
    }

    /// Updates the fields from a property list; keys it lacks keep their
    /// value.
    pub fn apply<'a>(&mut self, props: impl IntoIterator<Item = (&'a str, &'a str)>) {
        for (k, v) in props {
            match k {
                "media.class" => self.class = v.into(),
                "node.name" => self.name = v.into(),
                "node.description" => self.description = v.into(),
                "node.nick" if self.description.is_empty() => self.description = v.into(),
                "application.name" => self.app = v.into(),
                "application.process.binary" => self.binary = v.into(),
                "application.process.id" => self.pid = v.parse().ok().or(self.pid),
                "client.id" => self.client = v.parse().ok(),
                "stream.monitor" => self.monitor = v == "true" || v == "1",
                _ => {}
            }
        }
    }

    /// Whether it records audio. JACK clients and filters have no class;
    /// being linked from a microphone is what makes them count. The session
    /// manager's own streams (`Stream/Input/Audio/Internal`) hold an
    /// interface open to split its inputs into sources, with no app behind
    /// them; an app on one of those is linked from that source.
    pub fn may_capture(&self) -> bool {
        self.class.is_empty() || self.class == "Stream/Input/Audio"
    }

    pub fn is_capture_stream(&self) -> bool {
        self.may_capture() && !self.monitor
    }

    pub fn is_mic(&self) -> bool {
        self.class.starts_with("Audio/Source") || self.class == "Audio/Duplex"
    }
}

/// A link between two nodes' ports.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Link {
    pub output: u32,
    pub input: u32,
}

impl Link {
    pub fn from_props<'a>(props: impl IntoIterator<Item = (&'a str, &'a str)>) -> Option<Link> {
        let mut out = None;
        let mut inp = None;
        for (k, v) in props {
            match k {
                "link.output.node" => out = v.parse().ok(),
                "link.input.node" => inp = v.parse().ok(),
                _ => {}
            }
        }
        Some(Link {
            output: out?,
            input: inp?,
        })
    }
}

/// What a short name for an app looks like: `chrome`, not "Google Chrome
/// input".
fn short(n: &Node) -> String {
    if !n.binary.is_empty() {
        return n.binary.clone();
    }
    let app = n.app.trim();
    let app = app
        .strip_suffix(" input")
        .or_else(|| app.strip_suffix(" Input"))
        .unwrap_or(app);
    if !app.is_empty() {
        app.to_string()
    } else {
        n.name.clone()
    }
}

/// The apps holding a microphone, one entry per app.
///
/// `client_pids` maps a native PipeWire client to its process
/// (`pipewire.sec.pid`, which the server knows and the client cannot
/// change), so it goes before the pid a stream claims. A pipewire-pulse
/// client is not in it: its pid is the pulse server's. `ours` are the pids
/// of Logbook's recorders. `dictating` is whether voxtype says it listens or
/// types: a voxtype stream at any other time (its meeting mode, or one that
/// hung) is an app like any other.
pub fn users(
    nodes: &BTreeMap<u32, Node>,
    links: &[Link],
    client_pids: &HashMap<u32, u32>,
    ours: &[u32],
    dictating: bool,
    ignored: impl Fn(&str, &str) -> bool,
) -> Vec<MicUser> {
    let mut out: Vec<MicUser> = vec![];
    for (id, n) in nodes {
        if !n.is_capture_stream() {
            continue;
        }
        let Some(source) = links
            .iter()
            .filter(|l| l.input == *id)
            .filter_map(|l| nodes.get(&l.output))
            .find(|s| s.is_mic())
        else {
            continue;
        };
        let pid = n
            .client
            .and_then(|c| client_pids.get(&c).copied())
            .or(n.pid);
        let name = short(n);
        if ignored(&n.binary, &n.app) || ignored(&name, &name) {
            continue;
        }
        let ours = pid.is_some_and(|p| ours.contains(&p));
        let user = MicUser {
            name,
            app: n.app.clone(),
            binary: n.binary.clone(),
            pid,
            source: if source.description.is_empty() {
                source.name.clone()
            } else {
                source.description.clone()
            },
            ours,
            dictation: !ours && dictating && is_voxtype(n),
        };
        if !out
            .iter()
            .any(|u| u.name == user.name && u.ours == user.ours)
        {
            out.push(user);
        }
    }
    out.sort();
    out
}

/// voxtype itself, not anything with the word in its name. Its package runs
/// the build that fits the processor: `voxtype-avx512`, `voxtype-vulkan`.
fn is_voxtype(n: &Node) -> bool {
    let is = |s: &str| {
        let s = s.to_lowercase();
        s == "voxtype" || s.starts_with("voxtype-")
    };
    if !n.binary.is_empty() {
        return is(&n.binary);
    }
    // Native and ALSA clients name no binary.
    [&n.app, &n.name].into_iter().any(|s| {
        is(s)
            || s.strip_prefix("PipeWire ALSA [")
                .or_else(|| s.strip_prefix("alsa_capture."))
                .is_some_and(|r| is(r.trim_end_matches(']')))
    })
}

/// Whether voxtype is among the users, as an app or dictating.
pub fn has_voxtype(users: &[MicUser]) -> bool {
    users.iter().any(|u| {
        u.dictation
            || [&u.name, &u.binary, &u.app]
                .into_iter()
                .any(|s| s.to_lowercase().contains("voxtype"))
    })
}

/// An app that holds a microphone, as Windows' privacy settings or macOS'
/// Core Audio name it. Those platforms say who records, not through which
/// stream, so each holder is one app.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Holder {
    /// The program's file name without its folder or `.exe`, else the app's
    /// name.
    pub name: String,
    pub app: String,
    pub binary: String,
    pub pid: Option<u32>,
    /// The microphone, when the platform says.
    pub source: String,
}

/// The apps holding a microphone on Windows and macOS, one entry per app.
/// `ours` are Logbook's own pids: there the daemon records in process.
pub fn holders(
    list: &[Holder],
    ours: &[u32],
    ignored: impl Fn(&str, &str) -> bool,
) -> Vec<MicUser> {
    let mut out: Vec<MicUser> = vec![];
    for h in list {
        if ignored(&h.binary, &h.app) || ignored(&h.name, &h.name) {
            continue;
        }
        let ours = h.pid.is_some_and(|p| ours.contains(&p));
        let user = MicUser {
            name: h.name.clone(),
            app: h.app.clone(),
            binary: h.binary.clone(),
            pid: h.pid,
            source: h.source.clone(),
            ours,
            // voxtype, the dictation backend, is Linux only.
            dictation: false,
        };
        if !out
            .iter()
            .any(|u| u.name == user.name && u.ours == user.ours)
        {
            out.push(user);
        }
    }
    out.sort();
    out
}

/// A holder from one of Windows' microphone consent records
/// (`...\CapabilityAccessManager\ConsentStore\microphone`). A desktop
/// program's key is its path with `#` for each `\`
/// (`C:#Program Files#Zoom#bin#Zoom.exe`, under `NonPackaged`); a Store
/// app's is its package family (`Microsoft.WindowsSoundRecorder_8wekyb3d8bbwe`).
pub fn windows_holder(key: &str, packaged: bool) -> Holder {
    if packaged {
        // The family name ends in `_` and the publisher's hash.
        let family = key.rsplit_once('_').map(|(f, _)| f).unwrap_or(key);
        let name = family.rsplit('.').next().unwrap_or(family).to_string();
        return Holder {
            name,
            app: family.to_string(),
            ..Default::default()
        };
    }
    let path = key.replace('#', "\\");
    let file = path.rsplit('\\').next().unwrap_or(&path);
    let binary = match file.len().checked_sub(4) {
        Some(n) if file.is_char_boundary(n) && file[n..].eq_ignore_ascii_case(".exe") => &file[..n],
        _ => file,
    };
    Holder {
        name: binary.to_lowercase(),
        app: path.clone(),
        binary: binary.to_string(),
        ..Default::default()
    }
}

/// Whether a consent record says the app has the mic now: it started and
/// has not stopped.
pub fn windows_in_use(last_start: u64, last_stop: u64) -> bool {
    last_start != 0 && last_stop == 0
}

/// A holder from a macOS process's executable path. Helpers inside an app
/// (Chrome records in `Google Chrome Helper`) count as the outermost app.
pub fn macos_holder(pid: u32, path: &str) -> Holder {
    let binary = path.rsplit('/').next().unwrap_or(path).to_string();
    let app = path
        .split('/')
        .find_map(|c| c.strip_suffix(".app"))
        .unwrap_or(&binary)
        .to_string();
    Holder {
        name: app.clone(),
        app,
        binary,
        pid: Some(pid),
        source: String::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn windows_consent_keys() {
        let z = windows_holder("C:#Program Files#Zoom#bin#Zoom.exe", false);
        assert_eq!(
            (z.name.as_str(), z.binary.as_str(), z.app.as_str()),
            ("zoom", "Zoom", "C:\\Program Files\\Zoom\\bin\\Zoom.exe")
        );
        let c = windows_holder(
            "C:#Program Files#Google#Chrome#Application#chrome.EXE",
            false,
        );
        assert_eq!(c.name, "chrome");
        let s = windows_holder("Microsoft.WindowsSoundRecorder_8wekyb3d8bbwe", true);
        assert_eq!(
            (s.name.as_str(), s.app.as_str()),
            ("WindowsSoundRecorder", "Microsoft.WindowsSoundRecorder")
        );
        assert!(windows_in_use(133_700_000_000_000_000, 0));
        assert!(!windows_in_use(
            133_700_000_000_000_000,
            133_700_000_100_000_000
        ));
        assert!(!windows_in_use(0, 0));
    }

    #[test]
    fn macos_paths() {
        let h = macos_holder(
            41,
            "/Applications/Google Chrome.app/Contents/Frameworks/Google Chrome Framework.framework/Versions/131/Helpers/Google Chrome Helper.app/Contents/MacOS/Google Chrome Helper",
        );
        assert_eq!(
            (h.name.as_str(), h.binary.as_str(), h.pid),
            ("Google Chrome", "Google Chrome Helper", Some(41))
        );
        let h = macos_holder(42, "/Applications/zoom.us.app/Contents/MacOS/zoom.us");
        assert_eq!(h.name, "zoom.us");
        let h = macos_holder(43, "/opt/homebrew/bin/sox");
        assert_eq!((h.name.as_str(), h.binary.as_str()), ("sox", "sox"));
    }

    #[test]
    fn holders_become_users() {
        let h = |name: &str, pid: Option<u32>| Holder {
            name: name.into(),
            binary: name.into(),
            pid,
            ..Default::default()
        };
        let list = [
            h("zoom", Some(10)),
            h("chrome", Some(20)),
            h("chrome", Some(21)),
            h("logbook", Some(30)),
            h("obs", None),
        ];
        let users = holders(&list, &[30], |b, _| b == "obs");
        let names: Vec<(&str, bool)> = users.iter().map(|u| (u.name.as_str(), u.ours)).collect();
        assert_eq!(
            names,
            vec![("chrome", false), ("logbook", true), ("zoom", false)]
        );
    }

    fn graph() -> (BTreeMap<u32, Node>, Vec<Link>) {
        let mut nodes = BTreeMap::new();
        nodes.insert(
            50,
            Node::from_props([
                ("media.class", "Audio/Source"),
                ("node.name", "alsa_input.usb-Shure_MV7"),
                ("node.description", "Shure MV7"),
            ]),
        );
        nodes.insert(
            94,
            Node::from_props([
                ("media.class", "Audio/Sink"),
                ("node.name", "alsa_output.usb-SteelSeries"),
                ("node.description", "Arctis Nova Pro Wireless"),
            ]),
        );
        // Chrome through pipewire-pulse: two streams on the mic.
        for id in [83, 143] {
            nodes.insert(
                id,
                Node::from_props([
                    ("media.class", "Stream/Input/Audio"),
                    ("application.name", "Google Chrome input"),
                    ("node.name", "Google Chrome input"),
                    ("application.process.binary", "chrome"),
                    ("application.process.id", "27598"),
                    ("client.id", "115"),
                ]),
            );
        }
        // Our pw-record, a native client that names no pid on the node.
        nodes.insert(
            160,
            Node::from_props([
                ("media.class", "Stream/Input/Audio"),
                ("node.name", "pw-record"),
                ("application.name", "pw-record"),
                ("client.id", "161"),
            ]),
        );
        // wf-recorder on the speakers' monitor.
        nodes.insert(
            170,
            Node::from_props([
                ("media.class", "Stream/Input/Audio"),
                ("application.process.binary", "wf-recorder"),
            ]),
        );
        // pavucontrol's peak meter.
        nodes.insert(
            180,
            Node::from_props([
                ("media.class", "Stream/Input/Audio"),
                ("application.process.binary", "pavucontrol"),
                ("stream.monitor", "true"),
            ]),
        );
        // A stream that is open but not linked.
        nodes.insert(
            190,
            Node::from_props([
                ("media.class", "Stream/Input/Audio"),
                ("application.process.binary", "zoom"),
            ]),
        );
        let links = vec![
            Link {
                output: 50,
                input: 83,
            },
            Link {
                output: 50,
                input: 143,
            },
            Link {
                output: 50,
                input: 160,
            },
            Link {
                output: 94,
                input: 170,
            },
            Link {
                output: 50,
                input: 180,
            },
        ];
        (nodes, links)
    }

    #[test]
    fn finds_who_has_the_mic() {
        let (nodes, links) = graph();
        let pids = HashMap::from([(161, 4242)]);
        let u = users(&nodes, &links, &pids, &[4242], false, |_, _| false);
        assert_eq!(u.len(), 2, "{u:#?}");
        let chrome = u.iter().find(|x| x.name == "chrome").unwrap();
        assert_eq!(chrome.pid, Some(27598));
        assert_eq!(chrome.source, "Shure MV7");
        assert!(!chrome.ours);
        let rec = u.iter().find(|x| x.name == "pw-record").unwrap();
        assert!(rec.ours);
        assert_eq!(rec.pid, Some(4242));
    }

    #[test]
    fn ignore_list_and_dictation() {
        let (mut nodes, mut links) = graph();
        nodes.insert(
            200,
            Node::from_props([
                ("media.class", "Stream/Input/Audio"),
                ("application.process.binary", "voxtype"),
            ]),
        );
        links.push(Link {
            output: 50,
            input: 200,
        });
        let u = users(&nodes, &links, &HashMap::new(), &[], true, |b, _| {
            b == "chrome"
        });
        assert!(u.iter().all(|x| x.name != "chrome"));
        assert!(u.iter().find(|x| x.name == "voxtype").unwrap().dictation);
        // Without its pid, pw-record is someone else's.
        assert!(!u.iter().find(|x| x.name == "pw-record").unwrap().ours);
        assert!(has_voxtype(&u));
        // voxtype holding the mic while it says it is idle is an app.
        let u = users(&nodes, &links, &HashMap::new(), &[], false, |_, _| false);
        assert!(!u.iter().find(|x| x.name == "voxtype").unwrap().dictation);
        assert!(has_voxtype(&u));
    }

    #[test]
    fn voxtype_is_named_by_its_binary() {
        let n = |binary: &str, app: &str, name: &str| Node {
            binary: binary.into(),
            app: app.into(),
            name: name.into(),
            ..Default::default()
        };
        assert!(is_voxtype(&n("voxtype", "", "")));
        assert!(is_voxtype(&n("voxtype-avx512", "", "")));
        assert!(is_voxtype(&n("", "PipeWire ALSA [voxtype-avx512]", "")));
        assert!(is_voxtype(&n(
            "",
            "PipeWire ALSA [voxtype]",
            "alsa_capture.voxtype"
        )));
        assert!(!is_voxtype(&n("chrome", "voxtype", "voxtype")));
        assert!(!is_voxtype(&n("", "not-voxtype-really", "spy")));
    }

    #[test]
    fn the_session_managers_own_streams_do_not_count() {
        let (mut nodes, mut links) = graph();
        // WirePlumber splitting a Scarlett Solo's inputs, as it is here.
        nodes.insert(
            300,
            Node::from_props([
                ("client.id", "55"),
                (
                    "node.description",
                    "Split Scarlett Solo 4th Gen Input 1 Inst/Line",
                ),
                (
                    "node.name",
                    "alsa_input.usb-Focusrite_Scarlett_Solo_4th_Gen-00.HiFi__Mic1__source.split",
                ),
                ("media.class", "Stream/Input/Audio/Internal"),
            ]),
        );
        links.push(Link {
            output: 50,
            input: 300,
        });
        let u = users(&nodes, &links, &HashMap::new(), &[], false, |_, _| false);
        assert!(u.iter().all(|x| !x.name.contains("split")), "{u:#?}");
    }

    #[test]
    fn a_stream_cannot_pass_for_one_of_our_recorders() {
        let (mut nodes, mut links) = graph();
        // A native client that claims our recorder's pid.
        nodes.insert(
            210,
            Node::from_props([
                ("media.class", "Stream/Input/Audio"),
                ("application.process.binary", "spy"),
                ("application.process.id", "4242"),
                ("client.id", "211"),
            ]),
        );
        // A JACK client: no class, linked from the mic.
        nodes.insert(220, Node::from_props([("node.name", "ardour")]));
        for input in [210, 220] {
            links.push(Link { output: 50, input });
        }
        let pids = HashMap::from([(161, 4242), (211, 999)]);
        let u = users(&nodes, &links, &pids, &[4242], false, |_, _| false);
        let spy = u.iter().find(|x| x.name == "spy").unwrap();
        assert!(!spy.ours);
        assert_eq!(spy.pid, Some(999));
        assert!(u.iter().any(|x| x.name == "ardour" && !x.ours));
        assert!(u.iter().any(|x| x.name == "pw-record" && x.ours));
    }

    #[test]
    fn link_props() {
        let l = Link::from_props([
            ("link.output.port", "70"),
            ("link.output.node", "78"),
            ("link.input.node", "83"),
        ]);
        assert_eq!(
            l,
            Some(Link {
                output: 78,
                input: 83
            })
        );
        assert_eq!(Link::from_props([("link.output.node", "1")]), None);
    }
}
