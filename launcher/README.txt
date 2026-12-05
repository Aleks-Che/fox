Foxhound (pre-release)
======================

A compatibility layer that runs Xbox Series (GDK) executables on Windows.
It has been developed and tested against one title so far; other programs
are not expected to run without further work. No game files are included.

What you need
-------------
- The program's files (its folder with the .exe), from a copy you may run.
- Windows 11, or Windows 10 22H2: there the launcher offers to fetch
  Microsoft's newer Direct3D 12 runtime (about 20 MB, once) before the first
  start. Linux with Proton or Wine: not tested by us.
- A Direct3D 12 graphics card (Shader Model 6.6, mesh shaders) with a
  current driver. Developed on NVIDIA RTX; AMD runs, with defaults chosen
  for NVIDIA; Intel Arc is not tested.
- 32 GB of RAM recommended, 16 GB at least; RAM and page file together
  52 GB, or a page file that Windows manages. An SSD, and about 10 GB free
  for the caches.
- 12 GB of video memory for the Series X profile at 1440p. Less: choose the
  Series S profile ("1080p class").
- Only for DLSS: NVIDIA's Streamline SDK, downloaded by you
  (github.com/NVIDIA-RTX/Streamline, a release .zip; its licence does not let
  it be shipped here).
- Only for FSR: AMD's FidelityFX SDK 2.x, downloaded by you
  (github.com/GPUOpen-LibrariesAndSDKs/FidelityFX-SDK).

Start
-----
1. Unpack the whole .zip into one folder. Keep Foxhound.exe and victory.exe
   together.
2. Start Foxhound.exe. Windows may warn about an unknown publisher (the
   programs are not signed): "More info" > "Run anyway". You can build both
   programs yourself from the source instead (see the repository's README).
3. First start: choose the folder of the program to run. This is asked once.
   A shortcut "Foxhound" is put on the desktop, and "Recommended settings"
   is offered.
4. Folders (optional):
   "Streamline folder"  the unpacked Streamline SDK, for DLSS. A folder
                        named streamline beside Foxhound.exe is found.
   "FidelityFX folder"  the unpacked FidelityFX SDK, for FSR. A folder
                        named fidelityfx beside Foxhound.exe is found.
   "Cache folder"       where translated shaders and compiled pipelines
                        are kept (several GB). Choose another drive if C:
                        is short of room.
5. Choose your settings and press Play.
   "Recommended settings" checks this PC (graphics card and its memory,
   monitor, RAM, processor threads, Windows' GPU scheduling), shows what it
   would set, and sets it only if you agree. Only a 12 GB card with 32 GB of
   RAM was measured; for other hardware its choices are rules, not tests.
6. "Getting ready": the program's shaders are translated (a few minutes,
   once per version of Foxhound) and the pipelines earlier runs used are
   compiled (seconds; minutes after an update of Foxhound or of the graphics
   driver). Let it finish. Cancel keeps what is done; "Skip" compiles the
   pipelines while you play instead (slow at first in new scenes).
7. While playing, F1 opens the settings. Each one says whether it takes
   effect "at once" or "after restart". "Controls", "Restart the game" and
   "Quit the game" are there too. With "Statistics on screen" on (off by
   default) the upper left corner shows the frame rate; with frame
   generation on, a second figure shows the frames shown.

Controls
--------
A gamepad works. For keyboard and mouse, "Controls" in the launcher or the F1
menu gives every pad function two keys or mouse buttons and sets mouse look
(on/off, sensitivity, invert). Changes apply at once. Defaults: WASD move,
mouse or IJKL look, Enter or Space = A, Backspace = B, X = X, Y = Y,
Esc = Menu, Tab = View, Q/E = bumpers, right/left mouse button or Z/C =
left/right trigger, F or Shift = left stick press, H or middle button = right
stick press, arrow keys = d-pad.

Settings
--------
Resolution       1080p class = Series S profile (lightest);
                 1440p, 3440x1440 or 4K = Series X profile.
DLSS             Off / DLAA / Quality / Balanced / Performance. NVIDIA RTX,
                 needs the Streamline folder.
FSR upscaling    Off / FSR (FSR 4 where the driver offers it, else 3.1) /
                 FSR 3.1. Any card; used only when DLSS is off.
Frame Generation DLSS: RTX 40 or later, with DLSS. AMD FSR 2x: any card,
                 needs DLSS (not DLAA) or FSR upscaling. Best from a steady
                 30 fps.
Display          Fullscreen (borderless; black bars keep the picture's aspect
                 ratio when the monitor differs) / borderless window / window.
VRAM limit       The most video memory the layer plans with. Auto = what
                 Windows reports for your card.
Texture loading  All detail loaded (12 GB or more) / detail on demand.
Frame rate       The program's own 30 fps / 40 / 60 (experimental).
Process priority Normal / above normal / high.
Further switches One NAME=value a line; see the repository's README.

Where things are
----------------
Settings   %LOCALAPPDATA%\foxhound\launcher.ini
Logs       %LOCALAPPDATA%\foxhound\logs   (the "Logs" button; attach the
           newest foxhound-<date>-<time>.log to a bug report)
Caches     %LOCALAPPDATA%\victory\cache   (shaders and pipelines; safe to delete)
Saves      %LOCALAPPDATA%\victory\data
Mods       %LOCALAPPDATA%\victory\mods    (every .dll there is loaded; only
           ones you trust; remove them before reporting a problem)
Controls   %LOCALAPPDATA%\foxhound\controls.txt

Troubleshooting and known problems: the repository's README and the release
notes.
