# zenless-updater

Download, update or repair the Global version of Zenless Zone Zero on Linux. Updates and repairs reuse game data you already have and download only what's needed.

## What you need

- An existing Windows installation of the Global version of the game, or about 71 GiB of free space to download it
- Wine or Proton to play it, which the updater doesn't set up
- Rust and a C compiler, only if you build the updater yourself

## Download

Download `zenless-updater-…-linux-x86_64.tar.gz` from the latest release (or `linux-aarch64` on ARM) and unpack it:

```sh
tar xf zenless-updater-*-linux-x86_64.tar.gz
```

Use the `zenless-updater` program inside wherever the commands below say `./target/release/zenless-updater`.

## Build

Run this from the project folder:

```sh
cargo build --release --locked
```

## Download the game

If you don't have the game yet, download it into a new or empty folder:

```sh
./target/release/zenless-updater -d "/path/to/Zenless" install
```

Without `-d`, it goes into `~/Games/Zenless`. The updater shows the download size and asks for confirmation first. You can stop at any time with Ctrl+C. Run the same command again, with the same options, to continue where it left off. It also waits out short connection problems by itself.

This installs the base game with English voices. To choose other languages, add `--voice` with one or more of the [language codes](#add-a-voice-language), such as `--voice ja-jp`. To also get the optional content that the game would otherwise download later, about 17 GiB more, add `--full`.

If a new version comes out during the download, the updater finishes the version it started. Run `update` afterwards.

## Update your game

Close the game first. By default, the updater looks in `~/Games/Zenless`.

Check your game files and see how much needs to be downloaded, without changing anything:

```sh
./target/release/zenless-updater
```

Download and install the update:

```sh
./target/release/zenless-updater update
```

The updater shows a summary and asks for confirmation before making changes. If interrupted, run the same command again to resume.

To restore missing files, resource groups, or damaged launcher metadata, use `repair`. Like `update`, it targets the latest release and can upgrade an older installation.

```sh
./target/release/zenless-updater repair
```

### Add a voice language

The updater keeps the voice languages you already have installed, as listed by the game or shown by a language's main voice files. To add another one, list every language you want to keep with `--voice`, separated by commas. A language you leave out won't be updated that run. For example, to keep English and add Japanese:

```sh
./target/release/zenless-updater --voice en-us,ja-jp update
```

The languages are `en-us` (English), `ja-jp` (Japanese), `ko-kr` (Korean) and `zh-cn` (Chinese). Once a language is installed, it's detected automatically, so later updates don't need `--voice`.

## Use a different game folder

Add `-d` and the path to your game folder:

```sh
./target/release/zenless-updater -d "/path/to/Zenless" update
```

## Adjust the speed

The updater uses up to 4 threads to check files and downloads up to 8 pieces of data at a time. If you have a fast drive and internet connection, try 8 threads, which also doubles the downloads:

```sh
./target/release/zenless-updater -j 8 update
```

You can choose a value from 1 to 32, with at most 32 downloads at a time. Higher isn't always faster. On a hard disk, a lower value such as 1 may be faster.

For all available options:

```sh
./target/release/zenless-updater --help
```

## Use from Rust

The package also exports a blocking `zenless_updater` library. In a GUI, call `run` on a worker thread. Pass it options, a `Cancellation` handle, a progress callback, and a confirmation callback. `Options::new(Mode::Check, game_dir)` uses the CLI defaults with terminal output disabled. `Mode::Install` downloads the game into a folder that is new, empty or holds an interrupted install, and creates nothing before the confirmation. Progress reports the current phase (fetching, checking, or applying). While files are hashed, `scan()` on a clone of the handle returns the bytes checked so far and the total. `installation` reads the installed version and voice languages from local records, and `latest_version` asks which version is current, both without checking files. `install_target` tells whether a folder can be installed into, and whether it holds an unfinished install. A clone of the handle can cancel that invocation. An HTTP request already in progress may take until its timeout to finish.

Check never prompts. When Install, Update or Repair finds work to do, the confirmation callback receives a `&Report` before any changes are applied. Return `Ok(false)` to decline, including when a user dismisses a prompt or the UI disconnects. A check, decline, or no-op leaves game files and updater state untouched. The library uses the same official endpoints, integrity checks, lock, and game-closed guard as the CLI.
