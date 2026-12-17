# bdmount

Skip dumping a Blu-ray or UHD Blu-ray to MKV files on macOS. `bdmount` is a CLI app that presents the disc as a folder that encoders like HandBrake and ffmpeg can open so you can encode straight from the drive, **similar to how users on Windows use AnyDVD or XReveal**.

## How it Works 

Present an AACS-encrypted Blu-ray as a plain BDMV folder so the HandBrake GUI can Open Source it (presets and queue). Decryption is on the fly through MakeMKV’s `libmmbd`.

This does **not** replace MakeMKV. Install MakeMKV, put your evaluation or [beta key](https://forum.makemkv.com/forum/viewtopic.php?f=5&t=1053) in MakeMKV, then use `bdmount` to claim the drive and serve a folder. HandBrake stays the transcode UI.

We do **not** ship `libmmbd`. `bdmount` `dlopen`s it from `/Applications/MakeMKV.app`.

Exclusive-drive is the supported path: start **before** inserting the disc. We dissent the OS UDF mount of **Blu-ray** media (`IOBDMedia`). There is no `/Volumes/LABEL`. DVD and CD (including AVCHD) pass through to the OS.

## Requirements

- macOS 13+, an optical drive MakeMKV can use (LibreDrive helps)
- [MakeMKV](https://www.makemkv.com/) at `/Applications/MakeMKV.app` (already set up with a key)
- HandBrake.app for encode (warned, not required to mount)

Do not run MakeMKV.app and `bdmount` in the same session.

## Install

Download the zip from the GitHub Releases page. Unzip it and copy `bdmount` onto your `PATH`:

```sh
unzip bdmount.zip
mkdir -p ~/.local/bin
install -m 755 bdmount ~/.local/bin/bdmount
```

Add `~/.local/bin` to your `PATH` if it is not already there:

```sh
echo 'export PATH="$HOME/.local/bin:$PATH"' >> ~/.zshrc
source ~/.zshrc
```

macOS may quarantine a downloaded binary. If `bdmount` is blocked, clear that flag:

```sh
xattr -d com.apple.quarantine ~/.local/bin/bdmount
```

```sh
scripts/uninstall.sh    # unmount decrypted views and remove the binary
```

To compile from source, see [BUILD.md](BUILD.md).

## Usage

```sh
bdmount -v mount                 # every drive; start before insert
bdmount -v mount --device /dev/rdisk6 --device /dev/rdisk8
bdmount -v mount --strip-region  # also remove HDMV region/country checks
bdmount -v mount --strip-region --region B --country GB
bdmount backup /dev/rdisk6 ~/Movies/Movie --strip-region
bdmount backup /path/to/BDMV-parent ~/Movies/Movie.iso
bdmount backup /path/to/BDMV-parent ~/Movies/Movie --bdj auto --hdmv-fallback auto
bdmount backup /path/to/BDMV-parent ~/Movies/Movie --bdj patch --bdj-signatures strip
bdmount backup /path/to/BDMV-parent ~/Movies/Movie --hdmv-fallback direct
bdmount backup /Volumes/MOVIE ~/Movies/Movie.iso --region-free
bdmount backup /dev/rdisk3 ~/Movies/Movie --dvd-region-free --dvd-region 1
bdmount eject                    # every disc we are serving
bdmount eject --device /dev/rdisk6
bdmount status
bdmount status --json            # includes drives[]
bdmount unmount --all
bdmount list
bdmount probe [/dev/rdiskN]
```

## Region codes

`--strip-region` (also implied by `--region` or `--country`) rewrites HDMV navigation commands in `BDMV/MovieObject.bdmv` and `BDMV/BACKUP/MovieObject.bdmv`. Reads of PSR 20 (region A/B/C) and PSR 19 (country code) become immediate values, defaulting to region A and country `US`. The same flags work on `mount`, `watch`, and `backup`. Patching is refused unless the file parses and serializes back to the same bytes, and the extension-data offset is left as it was. Versions `0200` (BD-ROM), `0300` (Ultra HD), and `0030` are accepted.

`AACS/` is omitted from the mounted view unless you pass `--include-aacs`. `backup` always omits it.

`--bdj patch` rewrites `org.bluray.system.RegisterAccess` inside `BDMV/JAR` and `BDMV/BACKUP/JAR` (and unpacked class folders) to a small `com.z.v` shim, major class version 47. The shim forwards register calls and returns the chosen PSR 20 region (A=1, B=2, C=4) and, when set, PSR 19 country. Its own call to the real `RegisterAccess` is left alone. Known config files (`fp_config.txt`, `playbackconfig.xml`, `projectsettings.xml`, `settings.xml`, `startup.properties`, `bdlive.properties`) have `RegionCheckRequired` / `RegionCodeToCheckFor` updated. `--bdj-signatures strip` drops `SIG-BD00.SF` and the RSA block for VLC and libbluray, keeping `app.discroot.crt`. `--bdj-signatures rebuild` writes a new `MANIFEST.MF` and `SIG-BD00.SF` with `BDJ-Signature-Version: 1.0`. A hardware player can still reject the JAR: the studio key is not available. bdmount says so when the JAR was signed, and when classes look obfuscated.

`--hdmv-fallback direct` (or `auto` after a BD-J patch that does not apply) keeps every `.m2ts` and `.mpls` byte, drops `/BDMV/JAR` and `/AACS`, and writes a region-free `index.bdmv` and `MovieObject.bdmv` that auto-plays the main playlist and lists the other feature playlists. `--hdmv-fallback menu` lists every playlist as a title and points Top Menu at title 1. That menu is the player's title list, not a drawn button overlay.

If the disc has BD-J and neither flag is set, bdmount still warns that Java region checks are not patched yet.

The MovieObject parser and PSR 19 / PSR 20 patcher are adapted from [bd-region](https://github.com/zetafunction/bd-region) by Daniel Cheng, MIT License.

## Full-disc ISO

`backup` writes a folder. A destination that ends in `.iso`, or `--iso`, writes a disc image instead.

- Blu-ray (`BDMV/`): UDF 2.50, with a metadata partition. AACS is still omitted, and `--strip-region`, `--bdj`, and `--hdmv-fallback` run before the image is packed.
- DVD (`VIDEO_TS/VIDEO_TS.IFO` starting with `DVDVIDEO-VMG`): hybrid ISO 9660 + Joliet + UDF 1.02, built with `hdiutil makehybrid -iso -joliet -udf -udf-version 1.02`. That ships with macOS. On any other system the command stops and names `hdiutil` instead of writing a partial image.

`mount` is unchanged. A DVD or CD inserted while `bdmount mount` is waiting still appears under `/Volumes`.

## DVD region-free backup

Off unless you pass `--region-free` or `--dvd-region-free`. Without the flag a DVD backup is byte-for-byte, including CSS-scrambled VOBs. `--dvd-region N` (1–8) implies the flag and is the player region written over `SPRM(20)` reads.

With the flag:

- CSS-scrambled title and menu VOBs are decrypted with `libdvdcss`, loaded at runtime with `dlopen` the same way `libmmbd` is. This binary does not link the GPL library. If it is missing, backup stops and prints `brew install libdvdcss` instead of writing scrambled sectors. Set `BDMOUNT_LIBDVDCSS` to point at the library. Unreadable sectors (ARccOS / RipGuard, or a damaged disc) are padded with zeros and counted in a warning.
- After a `DVDVIDEO-VMG` check, byte `0x23` of `VIDEO_TS.IFO` and `VIDEO_TS.BUP` is set to `0x00`. A set bit in the original mask blocks that region; `0x00` allows every region.
- RCE checks that read `SPRM(20)` are rewritten in First Play, the VMG menus, and each `VTS_xx_0.IFO` menu and title PGC (and the matching `.BUP`). The read becomes an immediate of the disc's allowed region (lowest clear bit in the original mask, or `--dvd-region`). A wrong-region `Exit`, `Break`, or `JumpSS` back to First Play is replaced with eight zero bytes. Commands are not inserted, deleted, or reordered, so `Goto` line numbers stay valid. An encoding that cannot be rewritten in place is left alone and reported.

`watch` is engine-only. Do not use it as the product.

## Happy path

1. Leave the disc **out**. Quit MakeMKV. If `/Volumes` already shows a movie Blu-ray, eject it first.
2. Run `bdmount -v mount` in Terminal.app. The claim hook is already running; insert when it says waiting. If a movie BD is already under `/Volumes`, we politely unmount it (never force) and take over — unless HandBrake/MakeMKV still has it open.
3. Insert the Blu-ray. You should **not** get `/Volumes/<LABEL>`. The decrypted view is `~/BluRay Decrypted/<LABEL>`.
4. HandBrake → File → Open Source… → that folder.
5. Quit HandBrake, then `bdmount eject` (unmount + tray). Ctrl-C only releases the folder. **Never unplug** the USB enclosure while the drive is busy.

A DVD or camcorder AVCHD disc inserted while waiting appears under `/Volumes` in macOS as usual. We interfere with these.

## Throughput

Userspace UDF has no kernel UDF cache. The reader uses a 16 MiB sequential window, a 16 MiB prefetch slot, and buffered `/dev/diskN` when the block size is 2048.

## Safety

| Do | Do not |
|---|---|
| Start `bdmount mount` before inserting a Blu-ray | Insert first and hope we steal `/Volumes` |
| Quit HandBrake, then `bdmount eject` | USB-yank a busy drive |
| Use Disk Utility if eject is refused | `umount -f` on OS UDF |
| Power-button reboot if Finder is stuck | Share the drive with MakeMKV.app in the same session |
