<!-- Text for README.md. The version numbers in the file names stand for the current release. -->

## Linux server in two minutes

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
command that opens the port (TCP 47800) but does not change the firewall itself.

To share a folder only for the moment, no installation is needed:

```sh
./zipline-cli share ~/files --writable
```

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
  and stores it in the config folder, readable only by its owner. The variable `ZIPLINE_CODE` sets a code
  of your own.
- The config folder is `%APPDATA%\Zipline` on Windows and `~/.config/zipline` on Linux. The service uses
  `/var/lib/zipline`. The variable `ZIPLINE_CONFIG` chooses another folder.
- To use a code in a script, put it into `ZIPLINE_FROM_PASSWORD` or `ZIPLINE_TO_PASSWORD`.
