# Zipline

Fast parallel file transfer for Windows and Linux, with a desktop app and a command line version.

## Start

- **App:** `zipline`. Open a folder, select files, press Copy, open the destination, press Paste. The
  search box also looks inside subfolders.
- **Command line:** `zipline-cli`. Run it without arguments for help.
- **Build it yourself:** `cargo build --release`. For servers, without the window:
  `cargo build --release --no-default-features --bin zipline-cli`

## The window

It works like Windows Explorer: folders, drives and other computers on the left, one list of files on the right.

- **Copy:** select files, press **Copy** (or Ctrl+C), open the folder where they should go, press **Paste** (Ctrl+V).
  **Cut** moves them. Files can also be dropped into the window.
- **Details:** rest the mouse on a file or folder to see everything about it, including how big a folder is.
- **Quick preview:** select a file and press Space to see pictures, camera RAW photos and text. The arrow keys
  go on to the next file, Space closes it. This works for other computers too.
- **Columns:** the button next to Refresh shows folders side by side, as on a Mac, with a preview on the right.
  The left and right arrow keys move between them.
- **Right-click** for Open, Rename (F2), Delete (Del), Copy path and Properties. On this PC, Delete uses the
  Recycle Bin. On other computers and network drives there is none, so it is permanent there; Zipline asks first.
- **Search:** type in the box at the top right. It looks into subfolders too, also on other computers.
  `*.jpg` finds all files with this ending.
- **Other computers:** those that share something in your network appear on the left by themselves. Click one and
  enter its code once.

## Where it can copy from and to

| Place | Notes |
|---|---|
| Local disks, mapped drives, mounted network folders | |
| Windows shares (SMB) | On Linux, mount them first |
| Another computer with Zipline | Encrypted, see below |
| SFTP | Password or key file |
| FTP, FTPS | Plain FTP is not encrypted |
| WebDAV, Nextcloud | |
| S3 and compatible storage | |
| Web links | Download only |

## Between two computers

Windows and Linux can be mixed. In the app:

1. On one computer, press **Share this PC**, choose one or more folders and start sharing.
2. On the other, click the computer under **On your network** and enter the code. If it is not listed, choose
   **Add a PC, server or cloud** and enter the address too.

On the command line:

```sh
# On the first computer. It prints its address and code.
zipline-cli share /srv/files --writable --keep-code

# On the second one
export ZIPLINE_TO_PASSWORD="the code"
zipline-cli copy photos zipline://192.168.1.20/
```

In PowerShell, write `$env:ZIPLINE_TO_PASSWORD = "the code"` instead of the `export` line.

Port 47800 (TCP, and UDP to be found) has to be allowed by the firewall of the computer that shares. Both computers need the
same version of Zipline.

### Connect once, then use a name

This works the same on Windows and Linux, and in both directions. A computer can share and connect at the
same time.

```
zipline-cli find                 # computers in this network that share something
zipline-cli add nas              # looks for it, asks for its code once and remembers it
zipline-cli ls nas:
zipline-cli copy photos nas:/backup
zipline-cli copy nas:/backup/photos restored
zipline-cli places               # everything that is remembered
```

If the computer is not in the same network, give its address: `zipline-cli add nas zipline://ADDRESS`.
Other servers can be remembered too: `zipline-cli add web sftp://me@example.com`.

- The app and the command line share the list of remembered computers.
- Several folders can be shared at once: `zipline-cli share /srv/files /srv/photos`. They appear side by side.
- If a remembered computer in the local network gets another address, Zipline looks for it and checks with
  the code that it is the right one.
- Being found shows the name of the computer and its port to the network, nothing else. Finding uses
  UDP port 47800; without it, everything but `find` works.

## Linux server in two minutes

With one command, as your normal user. The last word is the name of a Windows share of that computer, or the
path of a folder. It downloads Zipline, asks before it changes anything, and shows the address and the code
at the end. Nothing has to be built.

```sh
bash <(curl -fsSL https://raw.githubusercontent.com/ray0189/zipline/main/packaging/easy-server.sh) Storage
```

Add `--read-only` if other computers should not change anything. Or step by step:

The command line version runs on any 64-bit Linux without installing anything else: Debian, Ubuntu, Fedora,
Alpine, a NAS or a Raspberry Pi with a 64-bit system.

1. Download the archive for the server from the releases page: `zipline-cli-…-linux-x86_64.tar.gz` for
   Intel and AMD processors, `zipline-cli-…-linux-aarch64.tar.gz` for ARM.
2. Extract it and run the installer with the folder to share:

   ```sh
   tar xzf zipline-cli-*-linux-x86_64.tar.gz
   cd zipline-cli-*-linux-x86_64
   sudo ./install-server.sh /srv/files --writable
   ```

3. The installer shows an address and a code. On your PC, open **Add a PC, server or cloud** and enter both.

Without `--writable`, other computers can only read. If a firewall is active, the installer shows the
commands that open the port (47800, TCP to connect and UDP to be found) but does not change the firewall itself.

To share a folder only for the moment, no installation is needed:

```sh
./zipline-cli share ~/files --writable
```

## NAS (Synology, QNAP, Unraid, TrueNAS SCALE)

These have their own way of starting programs, so use `nas.sh` instead of the installer. It keeps everything
in one folder and changes nothing in the system.

1. Find the processor type: open a terminal (SSH) on the NAS and run `uname -m`. `x86_64` and `aarch64` work.
2. Extract the matching `zipline-cli-…-linux-….tar.gz` into a folder on a data volume, for example
   `/volume1/zipline`. Do not put it into a shared folder that others can open.
3. Start it with the folders to share. It shows the address and the code:

   ```sh
   sudo sh /volume1/zipline/nas.sh start /volume1/photos /volume1/files --writable
   ```

4. Let the NAS run the same line at every start:
   - **Synology:** Control Panel > Task Scheduler > Create > Triggered Task > User-defined script, event Boot-up.
   - **Unraid:** the User Scripts plugin, "At Startup of Array".
   - **TrueNAS SCALE:** System > Advanced > Init/Shutdown Scripts, type Command, when Post Init.
   - **QNAP:** autorun.sh; how to turn it on depends on the model.

`nas.sh status` shows address and code again, `nas.sh stop` ends it. If the firewall of the NAS is on, allow
port 47800, TCP and UDP. Files that arrive belong to the user that started the script. Do not forward the
port to the internet.

## The service on the server

The installer sets up a systemd service that starts with the server. It needs a Linux with systemd.

| To do this | Run this |
|---|---|
| Show the address and code | `sudo cat /run/zipline/share.txt` |
| See whether it runs | `systemctl status zipline` |
| Read its messages | `sudo journalctl -u zipline` |
| Change the folder, port or rights | run `install-server.sh` again with the new choice |
| Update Zipline | run `install-server.sh` from the new archive with the same choices |
| Get a new code | `sudo systemctl stop zipline`, `sudo rm -r /var/lib/zipline`, `sudo systemctl start zipline` |
| Remove it | `sudo ./install-server.sh --uninstall` (the shared folder stays) |

The service runs as its own user, `zipline`, which has no rights besides the shared folder. A folder that
does not exist yet is created for this user. For an existing folder the installer never changes the owner;
if the user has no access, it shows the commands that give it access. Files that arrive belong to
`zipline`. Members of the group `zipline` can change them: `sudo usermod -aG zipline your-name`.

## Desktop app on Linux

Download `zipline-…-linux-x86_64.tar.gz`, extract it and start `./zipline`. The app needs a desktop with
OpenGL and a system from 2024 or later (glibc 2.39: Ubuntu 24.04, Debian 13, Fedora 40 or newer). On older
systems, use `zipline-cli`, which is in the same archive.

To build it yourself on Ubuntu or Debian:

```sh
sudo apt install build-essential perl pkg-config libxcb-render0-dev libxcb-shape0-dev \
    libxcb-xfixes0-dev libxkbcommon-dev libwayland-dev
cargo build --release
```

Without the desktop app, no libraries are needed:
`cargo build --release --no-default-features --bin zipline-cli`

## Where codes are stored

- `zipline-cli share` makes up a new code at every start. With `--keep-code` it keeps using the same one
  and stores it: on Windows in the Credential Manager, on Linux in the config folder, readable only by
  its owner. The variable `ZIPLINE_CODE` sets a code
  of your own.
- The config folder is `%APPDATA%\Zipline` on Windows and `~/.config/zipline` on Linux. The service uses
  `/var/lib/zipline`. The variable `ZIPLINE_CONFIG` chooses another folder.
- To use a code in a script, put it into `ZIPLINE_FROM_PASSWORD` or `ZIPLINE_TO_PASSWORD`.

## How it works

- **Local copies** use Zipline's own engine (`src/backend/copy.rs`). Small files are read and written in
  one step each, many at a time. On Windows, large files go through several requests at once, past the
  file cache. On Linux, the kernel copies large files where it can, which takes no time or space on Btrfs
  and XFS.
- **Zipline to Zipline** (`src/link`) runs over parallel TCP connections, each encrypted with the Noise
  protocol. Small files travel in bundles. Large files travel in parts of 16 MB; after an
  interruption, copying the same file again continues with the missing parts. Contents are compressed
  when that is quicker than sending them as they are.
- **Checking:** with "Check every copy", BLAKE3 checksums are compared. Moving always checks before an
  original is deleted.
- **What is kept:** contents and dates; on Windows also attributes and alternate streams for local
  copies; between Linux computers also permissions. Owners, access lists and extended attributes are not
  copied, and links are skipped and counted.

Windows keeps passwords and codes in the Credential Manager and settings in `%APPDATA%\Zipline`. On
Linux both are in `~/.config/zipline`; passwords are not encrypted there, but only the user can read them.

## Tests

`cargo test --release` runs everything on local folders and on connections inside this computer.

## License

[MIT](LICENSE)
