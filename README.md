# Reforged Alliance: the server

The online server of Reforged Alliance, an unofficial fan project for Supreme Commander: Forged Alliance.

## The program

One program, `sc64-server`: accounts by invite code, lobbies (open, or locked with a code), the lobby list, the relay for the games' traffic, the replay vault, and the files launchers update from. It holds no game files. Written 2026-11-30 (step 6).

## What it needs

- A small Linux server with a public IPv4 address. 1 CPU and 1 GB of memory are enough to start.
- Two ports open to the internet:
  - **TCP 16500**: the launchers' API (HTTPS).
  - **UDP 16501**: the relay. Every game's traffic passes through it, so nobody forwards a port at home.
- Disk: the database is small. Replays are about 1 MB per long game. Each published game build is about 15 MB.

## This project's server (set up 2026-11-30)

- Vultr, **207.148.13.142**, Ubuntu 26.10, 1 CPU, 1 GB. The launcher's `online.json` points at it.
- Logged into as root with the key `%USERPROFILE%\.ssh\sc64_vps` only: password logins over SSH are off (`/etc/ssh/sshd_config.d/00-sc64-keys-only.conf`). Vultr's web console still takes the root password.
- Day to day from your PC: `tools\server.ps1` (`-Status`, `-Invite 5`, `-Invites`, `-Users`, `-Ban NAME`, `-Upload`, `-Backup`).
- A new server program: build it (step 1 below), then `tools\server.ps1 -Backup` and `-Program`: the upload is checked by its SHA-256 on the server, the one before kept as `/usr/local/bin/sc64-server.previous` (`-ProgramBack` puts it back). Restarting closes the lobbies open then. First done 2026-11-30 (0.1.0 → 0.2.0, the launcher's lobby).
- Set up with `setup.sh` (beside this file): upload the Linux program, `sc64-server.service`, `setup.sh` and `files/` (from `publish/`) into `/root/sc64-upload/`, then `sh /root/sc64-upload/setup.sh`. It does steps 1–5 below in one go.

## Set it up (Ubuntu 24.04 or newer, as root)

1. Put the program on the server. It is built on your own PC as one Linux file with nothing to install beside it (6 MB):

   ```
   # on your PC, in server/ (Zig on the PATH: the project's venv has it, engines\fa-remaster\7fd310d\venv\Lib\site-packages\ziglang)
   cargo zigbuild --release --target x86_64-unknown-linux-musl
   scp target\x86_64-unknown-linux-musl\release\sc64-server root@<the server's address>:/usr/local/bin/sc64-server
   # on the server
   chmod 755 /usr/local/bin/sc64-server
   ```

   The other way is to build it on the server (about 10 minutes, and a 1 GB server may run short of memory):

   ```
   apt update && apt install -y build-essential curl
   curl https://sh.rustup.rs -sSf | sh -s -- -y
   # copy the server/ folder up first (scp -r server root@<address>:/root/sc64-server-src), then:
   cd /root/sc64-server-src && ~/.cargo/bin/cargo build --release
   install -m 755 target/release/sc64-server /usr/local/bin/sc64-server
   ```

2. Give it a user and a data folder:

   ```
   useradd --system --home /var/lib/sc64 --create-home sc64
   ```

3. Run it as a service. Copy `sc64-server.service` (beside this file) to `/etc/systemd/system/`, then:

   ```
   systemctl daemon-reload && systemctl enable --now sc64-server
   journalctl -u sc64-server -n 20
   ```

   Its first lines name the certificate's SHA-256. The launcher needs that value (below).

4. Open the two ports:

   ```
   ufw allow 22/tcp && ufw allow 16500/tcp && ufw allow 16501/udp && ufw enable
   ```

   If the hosting company has its own firewall page, open the same two ports there.

5. (0.7.5) The limits: `sh setup.sh limits` (setup.sh does them too). The server's open files go to 65536 (a drop-in, `/etc/systemd/system/sc64-server.service.d/limits.conf`; from its next restart), and the firewall turns away more than 64 connections at once from one address to port 16500 (a line marked `sc64-api-cap` in `/etc/ufw/before.rules`). The server holds its own connections to the same limits whatever the firewall does (`src/guard.rs`: TLS handshake 10 s, first request 15 s, 60 s without a byte, 64 at once per address, this machine's own address not counted; `serve --per-address N` changes the 64).

## Point the launcher at it

Fill in `launcher/online.json`, then rebuild the installer (`cargo tauri build` in `launcher/src-tauri`):

```json
{
  "server": "https://<the server's address>:16500",
  "pin": "<the certificate SHA-256 from the server's log>",
  "update_key": "<the public key tools/publish.ps1 printed when it made the update key>"
}
```

- `pin` ties the launcher to this one server: it talks to no other, so no domain name or bought certificate is needed. A new server, or a deleted `tls` folder, means a new pin and a new installer.
- `update_key` is the public half of the update key. The private half stays on your own PC (`%USERPROFILE%\.sc64\update.key`) and never goes on the server.

## Day to day (on the server, as the sc64 user)

All commands take `--data /var/lib/sc64/data`.

| Command | What it does |
|---|---|
| `sc64-server invite 5 --note "friends"` | Makes 5 invite codes. Each makes one account. |
| `sc64-server invites` | Lists the codes and who used each. |
| `sc64-server users` | Lists the accounts. |
| `sc64-server survival-table2 next` | Reforged Survival's Ranked weeks: the new waves (game build ui-110) from the coming Monday on. A later week's number instead of `next`, `off` for never, no word to look. A week never changes its waves, and the boards never mix the two. |
| `sc64-server ban <name>` / `unban <name>` | Bans an account and signs it out everywhere, or lets it back in. |

## Publishing an update

On your own PC:

```
powershell -File tools\publish.ps1 -Game -From play -Notes "what changed"
powershell -File tools\publish.ps1 -Launcher          # after cargo tauri build
scp publish\* root@<the server's address>:/var/lib/sc64/data/files/
```

Installed launchers ask the server at start and every half hour. They show "An update is available" with Continue. Each download is checked against the update key's signature before anything is installed.

## Back up

`/var/lib/sc64/data`: `sc64.db` (accounts, invites, the vault's index), `replays/`, and `tls/` (the certificate the launchers pin).

## 0.4.0 (2026-12-01): ratings, the match history, live replays, the map vault, moderation, the notice, the status page

What the launchers' new calls are is listed at the top of `src/more.rs`. What changed for whoever runs the server:

- **The database grows by itself.** The first start of 0.4.0 adds its columns and tables to an older `sc64.db` and keeps everything in it (`src/records.rs` migrate). Take a backup first anyway (`tools\server.ps1 -Backup`).
- **The status page:** `https://<address>:16500/status` (a browser warns about the server's own certificate; that's expected), and `/api/v1/status` as JSON. Neither needs a sign-in.
- **Admins** use the launcher's Players page (reports, mutes, bans, the notice) and its Map vault (approve or reject maps). Make an account an admin: `tools\server.ps1 -MakeAdmin <name>` (`-AdminOff` undoes it).
- **The map vault** keeps maps in `<data>/maps/<id>.zip` (64 MB at most each, 5 a day per account). Every map waits for an admin: `-Maps` lists the waiting ones, `-ApproveMap <id>` or `-RejectMap <id> -Note why`. Only community maps whose author allows it: the uploader says they made it or where its author allows it, the original game's map folders are refused, and the uploader's launcher refuses any `.scmap` that is byte for byte one of the install's.
- **Live replays** are kept in memory while a game runs (64 MB at most each), handed out `--live-delay` seconds behind (180 unless said), and dropped a quarter of an hour after the game ends.
- **Moderation:** `-Mute <name> [-Hours 24]`, `-Unmute`, `-Ban <name> [-BanDays 7] [-Reason x]` (no `-BanDays`: for good), `-Unban`, `-Reports [-All]`, `-ReportDone <id>`. A banned player is told why and for how long when they sign in; a ban signs them out everywhere and takes them out of their lobby.
- **The notice before maintenance:** `-Notice "text" [-Minutes 10]` (`-ClearNotice`), and `-Program -Warn 10` sets it, waits ten minutes, swaps the program, then takes it away. The running server reads `<data>/notice.json` every 5 seconds; every launcher shows it within a minute, and every open lobby gets it as a line at once. Games under way don't show it yet (the game has no place for it).
- **The relay** answers a ping (kind 5, `S6\x05` and 8 bytes, at most 50 a second an address) for the launchers' connection test.
- **Ratings** (`src/ratings.rs`): Weng and Lin's Bayesian approximation (Bradley-Terry, every pair of teams), from their 2011 paper; 1500 / 500 to start, shown as mean minus three uncertainties. A game is settled from its players' launchers' reports (`src/games.rs`): rated only with two sides of players, no AI, no sim mods, not a resumed save, three minutes at least, and two players' games agreeing on who won.

## 0.9.6 (2026-12-28): a game that no single relay reaches everybody of

- **Why:** a game's traffic went through one relay for everybody. With one player whose network blocks the main server and another who does not reach the remote relay (Moscow), no relay reaches both, and the game never connected.
- **What happens now:** such a game is split. The players who cannot reach the main relay use the remote one, everybody else the main one, and the main server joins the two (`src/bridge.rs`): for each player on the main side it holds one UDP socket, bound at the remote relay with that player's ticket there. Neither the launchers nor the remote relay's program change. A game that one relay reaches everybody of goes as before.
- **The log:** `lobby N relay: main + moscow (split: 6 on main, 3 on moscow), sealed (...)`. A start that ends without a battle is followed by `lobby N start ended (<class>): 5 of 9 member(s) bound at the main relay, 6 of 6 leg(s) bound at the remote relay, 5 sent game packets through the main relay` (counts only; `launch-stats.log` is as it was). Every start also says what its relay was chosen from: `lobby N pings: 9 members, 6 to main, 6 to moscow; 3 said main is unreachable, 0 too old for sealed traffic`.
- **What it needs:** UDP from this server to the remote relay's port, and the answers back; no port opens. If the last number in that line stays 0, that way is shut. At most 256 such sockets over all games (`MAX_LEGS`); a game that would need more is not split.

## 0.9.8 (2026-12-30): a player changes their name

- **`POST /api/v1/me/name {name, password}`**, once in 30 days, by the rules of sign-up; not in a lobby, a game, the 1v1 queue, or while a battle can still be gone back into.
- **The old name stays kept for its account for good** (the table `old_names`, made at the first start; nothing else in the database changes). Nobody else can sign up with it or take it. An older server program does not read that table: put back, it would let an old name be taken.
- **Follow the account:** friends, blocks, private chats, bans, mutes, ratings, boards, uploads, reports. **Stay as they were:** the names in chat lines said before, in old games and in replays; such a name still opens the player's page, which says "formerly" for 60 days.
- **Admin commands** (`ban`, `mute`, `admin`, `reset-code`, ...) take an old name too, and say what the account is called now.

## The rest of Reforged

The game: [Reforged-Alliance](https://github.com/drexilareforged-maker/Reforged-Alliance). The launcher:
[reforged-launcher](https://github.com/drexilareforged-maker/reforged-launcher). Downloads: [reforgedalliance.com](https://reforgedalliance.com).

## How Reforged is made

Reforged is designed, directed and tested by its project lead. Much of its code was written with an AI coding
assistant (Claude, by Anthropic), working to the project lead's plans and checked by the project's tests before each
release.

## Licence

MIT (see LICENSE).
