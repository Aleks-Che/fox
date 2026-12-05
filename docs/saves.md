# Game saves: where they are, backing them up, bringing them back

The layer gives a title one offline user. The program saves and loads through its
own menus as it would on the console; there is no separate "load" step in the
launcher. This page says where those saves end up on the PC and how to keep them.

## Where they are

Everything a title keeps lives in the **data folder**, never in the cache folder:

```
%LOCALAPPDATA%\victory\data\<title id>\
    saves\      the program's game saves
    storage\    its persistent local storage (settings and the like; some titles keep progress here too)
    temp\       temporary files (safe to lose)
```

* `<title id>` is the program's id, eight hexadecimal digits (one folder per title).
* The data folder can be moved: `DATA_DIR=<folder>` in the launcher's further switches
  (`VICTORY_DATA_DIR`), or `data_dir` in `victory.toml`. The folder named is the data
  folder itself, the one that holds the `<title id>` folders; copy them there first.
* "Clear old" and changing the cache folder in the launcher never touch the data folder.

Inside `saves` there is one folder for the offline user (`0009000000000001`), in it one
folder per save configuration of the program, and in that one folder per save container:

```
saves\0009000000000001\<configuration>\<container>~<16 hex digits>\v<N>\
    manifest    the container's exact name, display name and blob names
    0, 1, ...   the blobs, in the manifest's order
```

Each save writes a complete new version (`v<N+1>`) and only then lets the old one go, so a
crash or power cut leaves either the old save or the new one, never a mix. Folders ending
in `.new` or `.gone` are such leftovers and are cleaned up on the next start.

## Backing up

1. Close the game (F1, Quit, or close its window), so that no save is being written.
2. Copy the whole `%LOCALAPPDATA%\victory\data\<title id>` folder somewhere else
   (`saves` and `storage` together: the program may need both).

That copy is the backup. Nothing else is needed: the cache folder is rebuilt on its own.

## Bringing a backup back (or moving to another PC)

1. Close the game.
2. Rename the current `%LOCALAPPDATA%\victory\data\<title id>` folder (keep it until the
   restored saves work), and copy the backup in its place.
3. Start the game and load from its menu as usual.

Copy whole container folders (`<container>~<digits>`), not single files out of a `v<N>`
folder: the manifest and the blobs belong together.

## Saves from older builds of the layer

Builds before the versioned layout kept a container as a plain folder named after it, with
one file per blob and a `.display` file. Such folders found in a configuration folder are
converted on the next start (the log says "game save moved to the versioned layout"). A
backup made with an older build can therefore be copied back as it is.

## What does not work

* Saves from a console, or from other emulators or layers, are not converted. Their layout
  and encryption are not this layer's; there is no import tool.
* Cloud saves: the layer is offline and never syncs.
