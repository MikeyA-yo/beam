# Beam

Send files between your PC and your phone over Wi-Fi. Run Beam on the PC, scan the QR code with your phone, and use the page that opens. There's nothing to install on the phone and no account, and nothing goes through the internet.

<p align="center">
  <img src="docs/phone.png" alt="Beam's page on a phone: send files to the PC, share the clipboard, and download files from the PC" width="320">
</p>

- **Phone to PC:** pick files on the phone; they land in a folder on the PC, with a progress bar for each.
- **PC to phone:** files in that folder show up on the phone, ready to download. The list updates live as files are added.
- **Share from anywhere, without copying.** Switch the shared folder while Beam runs, or share single files from another drive. Nothing is copied onto the PC, which matters when its disk is full.
- **Direct connection, no router needed (Windows, experimental).** Beam can turn the PC into a Wi-Fi hotspot that the phone joins by scanning a code, so files go straight between them. Usually much faster than through a router.
- **Big files are fine.** Files are streamed to and from disk, never held in memory, so a multi-gigabyte video transfers like a small one. Downloads can resume.
- **Clipboard on request:** send text or an image to the PC's clipboard, or tap **Get from PC** to fetch what's on it: text, a screenshot, or an image file copied in Explorer. Beam never sends the PC's clipboard unless you tap.
- **One small program.** The phone page is built into it, and it works with no internet connection.

## Quick start

1. Download Beam for your PC from the [Releases](https://github.com/MikeyA-yo/beam/releases) page.
2. Run it. A QR code appears in the terminal, and a larger one opens in your browser.
3. Scan the QR code with your phone's camera, with the phone on the same Wi-Fi as the PC.

Files you send from the phone go to `Downloads/Beam` on the PC. Put files there (or pass them to Beam, see below) to make them available on the phone. Press **Ctrl+C** in the terminal to stop. The phone stays connected for 24 hours after scanning, even if you restart Beam in between, so you don't have to scan every time (see `--session` and `--no-expire` below).

### Windows

Double-click `beam-…-windows-x86_64.exe`, or run it from a terminal. Rename it to `beam.exe` and put it in a folder on your `PATH` to use it as the `beam` command.

The first time, you may see:

- **"Windows protected your PC"** (SmartScreen). Beam isn't code-signed yet. Click **More info**, then **Run anyway**.
- **A Windows Firewall prompt.** Allow access on **private networks**, otherwise the phone can't connect.

### macOS and Linux

Extract the archive and run `./beam` in a terminal. On macOS, if Gatekeeper refuses to open it because it's from an unidentified developer, run `xattr -d com.apple.quarantine beam` once.

### From source

With [Rust](https://rustup.rs) 1.88 or newer:

```
cargo install --git https://github.com/MikeyA-yo/beam
```

### Updating

From v0.2.0 on, run `beam update`. It downloads the newest release from GitHub, checks it against the release's checksums, and replaces the program in place. `beam update --check` only says whether there's a newer version. It uses the `curl` program that comes with Windows 10 and 11, macOS and Linux. If Beam lives in a system folder, run the update as an administrator (or with `sudo`).

On v0.1.0, download the new version from the [Releases](https://github.com/MikeyA-yo/beam/releases) page once.

## Usage

```
beam [OPTIONS] [FILES]...
```

| Command | What it does |
|---|---|
| `beam` | Share `Downloads/Beam` on port 8080 |
| `beam E:\Movies\film.mkv` | Also offer these files to the phone, from wherever they are: another drive, an external SSD. They're served in place, never copied. |
| `beam --dir D:\Transfers` | Share a different folder |
| `beam --port 9000` | Use a different port. If the port is taken, Beam tries the next few on its own. |
| `beam --no-open` | Don't open the QR code page in the browser; the terminal QR code is enough |
| `beam --session 7d` | Keep the phone connected for up to 7 days after it scans (default 24 hours). Use less, like `--session 30m`, on a PC that isn't yours. Beam remembers the choice for later runs. |
| `beam --no-expire` | Keep the phone connected until you start Beam with `--new-key`, so you never rescan. Only on your own PC. Beam remembers this too; `--session` turns expiry back on. |
| `beam --new-key` | Make a new QR code, so phones that scanned before have to scan again |
| `beam --hotspot` | Windows: turn this PC into a Wi-Fi hotspot and connect the phone straight to it (see below). Handy in a desktop shortcut. |
| `beam --help` | Show all options |

### Encrypt transfers with HTTPS

#### Create the certificate and key

Install `mkcert` on the PC running Beam. [mkcert installation instructions](https://github.com/FiloSottile/mkcert#installation)

Find the PC's LAN IP in the terminal link that Beam prints for your phone, then stop Beam. Open a terminal in a private folder outside the project and any shared folders. Replace `192.168.1.50` with that LAN IP before running these commands.

```sh
mkcert -install
mkcert -cert-file cert.pem -key-file key.pem localhost 127.0.0.1 192.168.1.50
```

`mkcert -install` creates a local certificate authority (CA) and adds it to the PC's trust store. The second command creates the two PEM files Beam needs. Keep `127.0.0.1` for the PC's QR page. If you use Beam's Windows hotspot, add `192.168.137.1` to the end of the second command. You can also add other LAN IPs shown by Beam.

Start Beam from the folder containing the new files. Restart the PC browser if it was open when you installed the CA.

```sh
beam --tls-cert cert.pem --tls-key key.pem
```

If you're running from source, use `cargo run -- --tls-cert /path/to/cert.pem --tls-key /path/to/key.pem` from the project checkout with the actual paths to both files.

#### Trust the certificate on your phone

On the PC, run `mkcert -CAROOT` and copy only `rootCA.pem` from the printed folder to your phone. Install only the CA you created on your own PC. Keep `rootCA-key.pem` and Beam's `key.pem` private and outside any shared folders. [mkcert mobile setup](https://github.com/FiloSottile/mkcert#mobile-devices)

- **Android.** In Settings, search for **Install a certificate**, choose **CA certificate**, and select `rootCA.pem`. The menu is usually under **Security & privacy → More security settings → Encryption & credentials**. [Android Settings certificate options](https://android.googlesource.com/platform/packages/apps/Settings/+/master/res/values-en-rCA/strings.xml)
- **iPhone.** Open `rootCA.pem` on the phone and install the profile from **Settings → Profile Downloaded**. Then go to **Settings → General → About → Certificate Trust Settings** and enable full trust for the mkcert root. [Apple profile installation](https://support.apple.com/en-gb/102400) · [Apple certificate trust settings](https://support.apple.com/en-ca/102390)

Scan the new HTTPS QR code after installing the root CA.

#### Troubleshoot browser certificate warnings

HTTPS encrypts the connection. The browser also checks that it trusts the certificate's issuer and that the certificate covers the IP in the URL. A self-signed certificate can trigger a warning even on `localhost`. [Chrome certificate verification](https://chromium.googlesource.com/chromium/src/net/+/HEAD/data/ssl/chrome_root_store/faq.md)

- **`NET::ERR_CERT_AUTHORITY_INVALID`.** Install the root CA on the device showing the warning and reopen the browser. On iPhone, also enable full trust.
- **`ERR_CERT_COMMON_NAME_INVALID`.** The IP in the QR link must be listed in the certificate's Subject Alternative Names. If the PC's LAN IP changed, create a new certificate with the current IP and restart Beam. You can reuse the same root CA.

On Linux, older versions of mkcert can skip the certificate store used by newer Chrome or Chromium. If the warning persists after `mkcert -install`, open `chrome://settings/certificates` in the browser, import the `rootCA.pem` from `mkcert -CAROOT` as a trusted root, and restart the browser. [Chromium certificate management](https://chromium.googlesource.com/chromium/src/+/main/docs/linux/cert_management.md) · [mkcert compatibility issue](https://github.com/FiloSottile/mkcert/issues/671)

### Connect the phone directly (Windows, experimental)

On the page that opens in your PC's browser, pick **Direct to this PC** and click **Turn on this PC's hotspot**, or start Beam with `beam --hotspot`. Then, on the phone:

1. Scan the first QR code with the camera and tap **Join**. The phone joins the PC's own Wi-Fi.
2. Scan the second QR code to open Beam.

Files then go straight between phone and PC instead of through a router, so every byte crosses the air once instead of twice, and Beam asks Windows for the faster 5 GHz band. Beam uses your Windows hotspot's existing name and password, and turns the hotspot off again when it stops (if it turned it on).

- **Speed depends on the band.** If the PC's own Wi-Fi is on 2.4 GHz, Windows may have to run the hotspot on 2.4 GHz too. Connecting the PC by cable, or to 5 GHz Wi-Fi, lets the hotspot use 5 GHz.
- **Already on your phone's hotspot?** Then this can't work: the phone has to leave its own hotspot to join the PC's, which cuts off the connection the PC's hotspot shares. You're already connected directly anyway; for more speed, set the phone's hotspot to 5 GHz in its hotspot settings.
- **Phone joined but Beam won't open?** Windows treats the hotspot as a public network. Allow Beam through Windows Firewall on **public** networks too.

### Folders and search on the phone

Folders inside the shared folder show on the phone above the files. Tap one to open it, and use the path bar or the phone's back button to go back up. While you're inside a folder, files you send from the phone are saved there; the **Send to PC** box says where. Tap the search button next to **Refresh** to find a file by name in the folder you're in and every folder inside it.

### Share another folder without restarting

The page that opens in your PC's browser, under the QR code, has a **Shared folder** box. Click **Choose folder…** and pick a folder in the usual Windows (or macOS, or Linux) folder window, or paste a folder path (in File Explorer, right-click the folder and choose **Copy as path**) and click **Share**. **Add files…** shares single files from anywhere on the PC, such as a film on an external drive, without copying them. The phone's list switches straight away, uploads go to the new folder, and the phone stays connected. Folders you shared earlier are listed there to switch back with one click, along with any files shared from elsewhere and a **Stop sharing** button for each.

Only the PC can do this. The phone can't change or even see which folder is shared, beyond its name.

Beam never overwrites anything: if a file with the same name exists, the new one is saved as `name (1).ext`. A transfer that's cut off leaves no partial file behind.

## If the phone can't connect

- **Same network.** The phone and the PC must be on the same Wi-Fi.
- **Moved to another Wi-Fi?** No need to restart Beam. When the PC joins a different network, Beam shows a new QR code in the terminal and in the browser page. Scan it once more with the phone.
- **Firewall.** On Windows, allow Beam through Windows Firewall on private networks, and make sure the Wi-Fi network is set to **Private**, not Public (Settings → Network & internet → Wi-Fi → your network).
- **Networks that block devices from seeing each other**, common on campus, hotel and office Wi-Fi. Use **Direct to this PC** (Windows), or turn on your phone's hotspot and connect the PC to it. Beam works the same way, and the transfer doesn't use mobile data.
- **Slow transfers?** Check the PC's Wi-Fi band: 2.4 GHz manages a few MB/s at best, 5 GHz several times that. Use 5 GHz Wi-Fi, a cable for the PC, or the direct connection above.
- **Several network adapters** (VPN, virtual machines). Beam prints every address it finds, and the browser page lets you switch between their QR codes. Try another one.

## Security

Beam is meant for networks you trust, like your home Wi-Fi or your own hotspot.

- **Only someone with the QR code can connect.** It carries a random key. Beam remembers the key for the session length (24 hours by default, `--session` up to 7 days), so it survives a restart, then makes a new one. The phone keeps it as a login cookie for the same length. With `--no-expire` the key never runs out, so anyone who ever got the QR code (a photo of your screen, say) can connect whenever Beam runs, until you use `--new-key`. `--new-key` makes a new key at once, so every phone that scanned before is shut out. The key is saved in your own app-data folder on the PC, which other accounts can't read.
- **HTTP is the default.** Someone who can observe traffic on the network can read the files and clipboard contents you send. Avoid public Wi-Fi, or use your phone's hotspot.
- **HTTPS is opt-in.** Supply a certificate and key to encrypt traffic. With a local certificate authority, your phone can verify Beam's identity after you install and trust its root certificate on the phone. [HTTPS setup](#encrypt-transfers-with-https)
- **Only what you share is exposed:** the shared folder, and any single files you add. File names from the phone are cleaned, so they can't escape the folder or overwrite files, and downloads can't reach anything else. Only the PC itself can change what's shared, never the phone.
- **The clipboard is read only when you tap Get from PC.** Its contents never appear in Beam's log; only the type and size do.
- **Beam makes no internet connections and collects no data.** The one exception is `beam update`, which contacts GitHub only when you run it. Beam never checks for updates on its own.

## Platform support

| | Status |
|---|---|
| Windows 10 and 11 | Main platform, tested |
| macOS, Linux | Built and tested automatically, but less tried in real use. Clipboard images are Windows-only for now; clipboard text works everywhere. |
| Android (Chrome) | Tested |
| iPhone (Safari) | Tested |

## Building

```
cargo build --release
cargo test
```

The binary ends up in `target/release/`. The phone page lives in [`web/index.html`](web/index.html) and is built into the binary, so there's no separate frontend build. [PRD.md](PRD.md) describes how Beam is meant to behave.

## License

Licensed under either of [Apache License, Version 2.0](LICENSE-APACHE) or [MIT license](LICENSE-MIT), at your option.
