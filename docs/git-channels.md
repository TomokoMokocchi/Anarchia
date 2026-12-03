# Git channels (design)

A channel type in servers that holds a git repository, hosted by nobody: every member who follows the
channel keeps a full copy, and copies sync member-to-member over Tor. No server, no central host,
no account anywhere.

## What the user sees

- A new channel kind next to text / voice / threads: **📦 repo** (name prefix `📦 `, like `🔊 ` and `🧵 `).
- Opening it shows the repository: branches, the commit log, a file browser, file contents (text with
  syntax-free monospace, images inline), and the README rendered at the top.
- **Desktop** works with the user's real `git`: the channel has a **Clone** button that shows a local
  path (`file:///…/repo.git`). `git clone`, `git pull` and `git push` against it like any remote.
  Anarchia notices new commits pushed there and sends them to the other members.
- **Phones / the VM** (no git installed): browse everything, plus small edits in the app (edit a file,
  write a message, commit) — no command line needed.
- Each push shows in the channel as a small post ("Ray pushed 3 commits to main"), so people see activity.

## Where the data lives

- One bare repository per channel on each member's device: `<data>/git/<server>/<channel>.git`.
- Written and read with `gix` (pure Rust): the same code on Windows, Linux, macOS, Android; no git
  binary needed by the app itself.
- Members choose per channel whether to keep a copy ("Follow repository"); only followers sync.

## Sync protocol (new `Packet` variants, appended)

- `GitRefs { channel, refs: Vec<RefUpdate> }` — the branches I have. A `RefUpdate` is
  `{ name, oid, prev, pusher, at, sig }`, signed by whoever pushed it, so a ref can travel through
  anyone without being forged.
- `GitWant { channel, oids }` — send me these commits (and whatever they need that I lack).
- `GitPack { channel, part, of, data }` — a pack file, in parts of at most 512 KB.
- `GitFollow { channel, on }` — I keep (or stopped keeping) a copy: who to sync with.

Flow: on a push (or when two followers connect), each side sends `GitRefs`. Anyone behind asks with
`GitWant`; the other builds a thin pack of exactly what's missing (`gix`) and sends it in parts. The
receiver checks the pack, stores it, then moves its refs. Followers keep a small mesh (like threads:
up to 30 live, the rest reached through them), so a push spreads without everyone connecting to everyone.

**Offline members:** the newest signed refs (tiny) also go into the host's cloud bulletin, so someone
coming back knows what's new and fetches the objects from whichever follower is online.

## Rules

- **Who may push:** anyone who may post in the channel (roles decide, as for text channels). Every
  `RefUpdate` is checked: valid signature, the pusher may post, and it's a fast-forward of what I have.
- **Force-push** (non-fast-forward) only by the owner or people with "Manage channels".
- **Two pushes at once** to the same branch from the same starting point: the later one wins
  (ties by pusher id, so every copy agrees), and the other is kept as
  `refs/anarchia/conflicts/<pusher>/<branch>` — nothing is lost; the UI shows it to merge.
- **Limits:** 50 MB per file, a per-repository soft limit (200 MB default, the server owner can change
  it), packs in 512 KB parts with the same pacing as file transfers.
- Deleting a branch is a signed `RefUpdate` to the zero id (same permission as force-push).

## Status

- Phase 1 (done 2026-12-02): channel type, follow / stop following, the local bare repository with its
  clone address, the viewer (branches, files, README, commits).
- Phase 2 (done 2026-12-02): followers find each other (`GitFollow`), signed branch updates
  (`GitRefs`), missing objects on request (`GitWant` / `GitObjects`), fast-forward checks, force-push
  for the owner and "Manage channels", conflict branches under `refs/anarchia/conflicts/`.
- Also done 2026-12-02: phase 3 (the host's bulletin carries the branches of the repositories it
  follows; a member who was away fetches from any follower), push posts in the channel (Activity
  tab), phase 5 (edit a file / new file / first README in the app, any folder depth).
- Also done: branch deletion (owner / "Manage channels"; anyone else's local delete is undone),
  conflict branches listed in the repository screen with the git command to fetch them, a 200 MB
  limit per copy (it stops fetching past it), and members may push in community repositories
  (the owner can limit a repository channel to some roles, as any channel).
- In-app merge of conflict branches (done 2026-12-02): "Merge into <branch>" next to each one. It fast-forwards or makes a merge commit (no git needed). If files clash nothing changes, and the app names the files to merge with git.
- Open: a per-repository size limit the owner sets. The signed server formats (`ServerMeta`, `Layout`) would need a new field, which older apps can't read, so this waits for a format version bump.

## Phases

1. Channel type, local bare repository per channel, the viewer (branches, log, tree, file, README),
   and the desktop clone path with a watcher that notices pushes.
2. P2P sync between followers: `GitRefs` / `GitWant` / `GitPack`, fast-forward checks, push posts.
3. Signed refs in the host's bulletin for members who were offline.
4. Permissions, force-push, conflict refs and the merge hint in the UI.
5. Phones / VM: in-app edit-and-commit.
