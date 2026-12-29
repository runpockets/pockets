# Create a Pocket with an external agent

Start a project in Pockets or link source created in your preferred coding
tool. Development happens in that tool; Pockets manages live preview,
installation and updates without needing a model connection for this workflow.

## Normal user workflow

1. In **New pocket**, enter a **Pocket name**. Check **Folder & ID**, then choose
   **Choose folder…**. Select a parent directory or type a path and press Enter.
   On a remote dashboard the folders belong to the displayed host. Check the
   full destination and choose **Create here**. Pockets writes a new subfolder
   and registers a linked draft. Nothing runs during creation.
   - Choose a folder outside other linked Pockets so their source snapshots stay
     separate. The picker offers a sibling location when you are inside one.
   - A moved or missing folder stays reserved by its Pocket. Open **Manage
     existing Pocket** to relink or unlink it, or use a different destination.
2. To work with an existing folder, open **Local folder** and select
   **Choose local folder…**.
   - For a folder with `pocket.yaml`, check the displayed name and ID and choose
     **Link folder** (or run `pockets link .`).
   - **Create separate folder** puts a fresh starter in a `pocket/` subfolder
     when available. Choose **Change location** to put it elsewhere. The
     starter leaves existing files alone and gives you a prompt for your coding tool.
   - **Adapt this folder in place** is preselected on a non-default Git branch
     when available. Check the list of changes before choosing **Adapt & link
     folder**. This adds a manifest, missing Pocket instructions and ignore
     files, and a placeholder Containerfile if needed. It may append a section
     to an existing `AGENTS.md`. A detected Compose file is referenced in place.
     The CLI equivalent is `pockets init [path]`.
3. Use **Open folder** or **Copy folder path** beside the linked path. Open the
   folder as your coding tool’s workspace. The starter’s `AGENTS.md` points to
   the runtime requirements in `POCKETS.md`.
4. You can also start from a catalog entry, repository, Compose file or example.
   - **Pockets Hub** copies a selected Pocket into Drafts for review.
   - **GitHub** lets you pull any public Pocket repository directly, or wrap/import any non-Pocket GitHub repository (`Create wrapper`, `Import Compose`, or `Download source`).
   - **Paste Compose** saves the YAML as source. Remove credentials before pasting. Use references such as `${DB_PASSWORD}`, declare the corresponding secrets under `runtimeVariables` and set their values in **Runtime variables**. Pockets checks common environment keys for inline credentials. Review the rest of the file yourself. Inspection alone does not establish build readiness.
   - **Try a guided example** creates a real Todo List draft. Choose **Start walkthrough** for the simulated coding session. Copying the prompt is optional.
   - When importing a non-Pocket repository, you can leave **Watch upstream repository for updates** checked (or add a watched GitHub repo later under **Updates → Watch upstream** / **Watch upstream repo…** on any linked Pocket — an explicit watch takes precedence over a Git `origin` remote so publishing a wrapper to your own GitHub repo never disables upstream release alerts).
   - For Git forks with a secondary `upstream` remote (`git remote add upstream ...`), Pockets automatically checks `upstream` ahead of `origin` so fork maintainers on a dedicated `pockets` branch receive upstream alerts and tailored merge prompts. See [Pockets Hub — Maintaining an upstream repository](pockets-hub.md#maintaining-an-upstream-repository-for-pockets-hub).
   - Watched repositories track new GitHub releases, tags, and commits. Because wrapped Pockets are adapted rather than direct Git clones of a Pocket repo, Pockets does not auto-pull them — when a new release appears, click **Copy AI upgrade prompt** to have your coding tool review and apply the upgrade, then click **Update** in Pockets.
5. For a starter, choose **Start** in the preview pane. Saved edits refresh automatically while you work in your coding tool. Stopping Preview discards its temporary data. Compose Pockets skip Live Preview. Adapt and validate their configuration before building.
6. Choose **Build & start** for the first installation or **Update** for an
   installed app (Pockets automatically syncs your linked folder before
   building, or you can click **Sync source** first to review changes). These
   are explicit deployment actions; editing source never deploys. Before
   replacing an installed container on **Update**, Pockets stops the container
   to quiesce writes and captures an automatic pre-update data volume snapshot
   (up to 4 GiB if the disk has room, last 2 kept). If the snapshot fails, the
   update stops, the installed version comes back with its data unchanged, and
   the Pocket offers a one-time **Update without a snapshot**. If Pockets or the
   container engine stops partway through an update, the installed version is
   brought back the next time the Pocket starts. If an update keeps failing, one
   of the two kept snapshots is always the one from before the first failure.
   Under **Data**, **Restore…** checks a snapshot and lists what it will change
   before you confirm. Pockets saves your current data first and keeps the latest
   copy, so **Undo restore…** can bring it back. If there is no room for that
   copy, nothing is restored. The first install opens the Pocket's named
   `.localhost` site on its assigned port. Installed-app **Open**, or
   **Start** on a stopped card, starts the app and opens the same address.
   **Stop** retains data.

   A Pocket stays tied to the container engine it was installed on, so it never
   starts with empty data by accident. If you copy Pockets' data folder to a new
   computer, or recreate the Podman machine, the Pocket's card offers
   **Recover this Pocket**. Pockets rebuilds the installed version, puts back
   the data from a backup file or stored snapshot, and leaves the Pocket
   stopped for you to start. If recovery fails, nothing is unlocked and you can
   try again. Starting without the old data takes a separate confirmation.
   Pockets also checks for previously initialized volumes that have disappeared.
   Recover the missing data before starting, updating or backing up the Pocket.
   On native Linux with Podman, Pockets also checks which host owns the data.
   Pockets from older versions keep working after an update if their data is
   there. Otherwise recover them once.

   To move a Pocket without copying the data folder, choose **Data → Back up
   whole Pocket…**. One file holds its data, settings, secrets, working source
   and installed version. **The file is not encrypted**, so anyone who opens it
   can read those secrets. On the other computer, choose **New → Backup
   file**. Pockets checks the whole file, rebuilds the Pocket, restores its data
   and leaves it stopped. It needs the same container engine (Docker or Podman)
   and never replaces a Pocket that is already there. Connected folders, network
   drives, Tailscale and LAN sharing, the linked source folder, data snapshots
   and older versions are not in the file. The limit is 4 GiB. **Export backup…**
   still saves the data alone.

   To keep encrypted backups on an external drive or in another folder, open
   **Encrypted backups** on the Live pockets page and choose a folder. Pockets
   shows a **recovery key**: store it away from this computer, because nothing
   else opens the backups if the computer is lost. **Back up now** saves the same
   contents as a whole-Pocket file, with the same limit, and adds only what
   changed. The Pocket stops while its data is copied and runs again before the
   copy is encrypted. Pockets reads each new encrypted backup back and compares
   it with the export before listing it. If you upgraded a standalone copy
   from an older release and the helper is missing, choose **Install restic**
   here to download it from the matching Pockets release.
   Tick **Back up daily** to have Pockets do this once a day while it is running.
   If the drive is not connected, the backup waits for it. Of these automatic
   backups, Pockets keeps the newest for each of the last 7 days, 4 weeks and 6
   months that have one. Backups you make yourself are kept. Old ones
   are removed about once a week. Pockets reads every backup in full once a
   month and again before removing old ones, and removes nothing if it finds
   damage. You can still back up and restore while it reads. The section says
   **Needs attention** when something fails or a Pocket goes 3 days without its
   daily backup.
   **Restore…** puts a backup's data back into its Pocket and keeps an undo copy.
   On another computer, choose the same folder and enter the recovery key, then
   **Bring back** each Pocket.

Live Preview supports both dependency-free root `server.js` apps (instant live
reload with cached Node) and adapted custom `Containerfile` stacks (cached preview
builds into the isolated preview sandbox) on Docker or Podman. Use **Preview API
access** for approved, read-only HTTPS requests. Use clearly labeled sample data for
unsupported connections. See [live preview](live-preview.md) for the runtime contract.

Source capture filters out local data directories, common credential files and caches. Keep secrets out of source files. It never copies local
development `data/` into installed volumes. Source history remains in Pockets;
while linked, restore in your coding tool and Sync rather than overwriting the
external folder from a managed revision. If creation fails after writing files,
review the reported location. For a complete starter, use **Local folder → Link folder** to recover. For an import, check whether Pockets removed the incomplete folder before retrying.

## Runtime variables

Open **Runtime variables** for a saved Pocket and choose **Preview** or
**Installed app**. Variables declared under `runtimeVariables` in `pocket.yaml`
appear automatically with their purpose, required status, and secret/plain type
pre-selected. Any undeclared `process.env` reads detected in the Pocket's source
also appear as one-click suggestions, and you can still add plain configuration
such as `CURRENCY` or a secret such as `PRICING_API_KEY` manually. A saved
secret shows its name and can be replaced or removed. Values stay out of
`pocket.yaml` and source snapshots in Pockets' owner-only host vault.

Start Preview to let the preview code read its values as environment variables.
Opening a stopped installed app applies its Installed app values. Restart the
relevant environment to apply a change or removal. Updates to a running app and
rollbacks keep its active values. Use development credentials for Preview,
since linked code runs again on live reload.

Runtime settings belong to the native Pocket ID. Relinking source, restoring a
revision, and updating an install preserve the saved settings. On Podman, Pockets
sends values to [Podman secrets](https://docs.podman.io/en/latest/markdown/podman-secret-create.1.html)
through standard input; on Docker, Pockets uses an ephemeral `0600` `--env-file`
removed immediately after launch. Values stay out of source, build contexts,
revision history, and engine command arguments. Deleting the Pocket clears its
settings. App code can read its assigned values and should keep them out of its
own logs and HTTP responses.

## Source creation tools (agents and developers)

From the Pockets repository after `npm ci`:

```sh
npm run pocket -- create ./my-pocket
npm run pocket -- validate ./my-pocket/pocket.yaml
```

Pockets bundles the same `templates/basic-pocket` text starter used by this
CLI. It includes a manifest, container definition, health endpoint, tests,
formatter scripts, and coding-tool instructions.
The CLI destination must be new; its final directory name becomes
the Pocket manifest ID and its title-cased display name. The web UI permits a
separate display name. Neither path installs dependencies or executes code.

Review the generated code, then run its tests:

```sh
cd my-pocket
npm test
```

Only the formatter needs a development dependency installation; the starter server and tests use Node's standard library. The generated project's README contains local execution and explicit container build instructions.

The validator uses the canonical JSON Schema with a single plain YAML document, no anchors/aliases, and a 128 KiB size limit. Errors identify invalid fields. It never pulls images, executes code, or fetches schemas from the network. A valid manifest is not a security endorsement.

## Agent workflow

Ask a fresh coding-agent session:

> Read `agent/skills/create-pocket/SKILL.md` in this repository. Create a Pocket that [describe one small application]. Work in a new directory, keep persistent data under `/data`, and do not build or run containers without approval.

For a project already created in Pockets, open its source folder in the coding
tool and ask it to work from `AGENTS.md` and `POCKETS.md`. The repository
skill is also available as a portable instruction file.

An execution approval should identify the activity and scope. For example, approve running the generated project's focused tests without also approving a container build or system installation.

## Current boundary

Use the linked workflow to keep one project identity through repeated edits
and updates. The older **Import pocket** action captures a separate snapshot;
re-importing is not an update or data migration. Native installation IDs keep
duplicate manifest names separate. Never alter the bundled Hello manifest to
impersonate an installation.

Every saved Pocket opens in the development workspace. Choose **Export saved
source…** and pick a parent directory to link a new copy of its verified
working snapshot. The new subfolder is named after the Pocket’s manifest ID.
Choose **Link development folder** (or run `pockets link .`) if you already have the source. Both paths
keep the Pocket’s identity, revision history, installed image and data volume.
