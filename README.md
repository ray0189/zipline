# Zipline

Fast parallel file transfer for Windows, with a desktop app and a command line version.

## Start

- **App:** `target\release\zipline.exe`. Pick files on the left, open a folder on the right, press Copy.
- **Command line:** `target\release\zipline-cli.exe`. Run it without arguments for help.
- **Build it yourself:** `cargo build --release`

## Where it can copy from and to

| Place | Notes |
|---|---|
| Local disks, mapped drives, Windows shares (SMB), mounted NFS | |
| Another PC with Zipline | Encrypted, see below |
| SFTP | Password or key file |
| FTP, FTPS | Plain FTP is not encrypted |
| WebDAV, Nextcloud | |
| S3 and compatible storage | |
| Web links | Download only |

## Between two PCs

1. On one PC, press **Share this PC**, choose a folder and start sharing.
2. On the other, open the **This PC** menu, choose **Add a PC, server or cloud**, and enter the address and code.

Or on the command line:

```powershell
zipline-cli share D:\Files --writable
$env:ZIPLINE_TO_PASSWORD = "the code"; zipline-cli copy C:\Photos zipline://192.168.1.20/
```

Port 47800 (TCP) has to be allowed by the firewall of the PC that shares.

## How it works

- **Local copies** use Zipline's own engine (`src/backend/copy.rs`), not the Windows copy function. Small
  files are read and written in one step each, many at a time. Large files go through several
  requests at once, past the file cache.
- **Zipline to Zipline** (`src/link`) runs over parallel TCP connections, each encrypted with the Noise
  protocol. Small files travel in bundles. Large files travel in parts of 16 MB; after an
  interruption, copying the same file again continues with the missing parts.
- **Checking:** with "Check every copy", BLAKE3 checksums are compared. Moving always checks before an
  original is deleted.

Passwords and codes are kept in the Windows Credential Manager, settings in `%APPDATA%\Zipline`.

## Tests

`cargo test --release` runs everything on local folders and on connections inside this computer.
