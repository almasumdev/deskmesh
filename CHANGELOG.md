# Changelog

All notable changes to DeskMesh. Versions follow [semantic versioning](https://semver.org) while in 0.x: a new minor version may need every computer updated, and a patch version never does.

## 0.1.14 (16 November 2026)

No more keys that stay "held", and clicks land exactly.

- **Fixed: keys pressed by themselves on the next computer.** Locking Windows with Win+L hides both keys being let go, and DeskMesh went on counting them as held, then pressed them on the next computer the pointer went to. There, Super+L locked the screen, and a Win key left "held" dragged, minimised and opened things. Now only modifier keys cross an edge, held keys are forgotten on a lock or administrator screen, and they are checked against the system every half second.
- **A computer that can't take input says so.** A locked Windows PC, or a Linux desktop on Wayland that is locked or still starting, refuses control, and the pointer stays where it is with a message instead of vanishing.
- **Wayland after a lock.** The laptop is back within a few seconds of unlocking (it could take 30), and the pointer no longer crawls or stretches clicks into drags while the desktop is setting up again.
- **Clicks land where the hand was.** Every button press carries the pointer's exact place, so a lost movement packet can't shift a click.
- **No accidental double clicks on a Mac.** Double clicks are counted by when they were pressed, not when they arrived, so two clicks delivered together after a Wi-Fi stall stay two clicks.
- **A Mac in use stays awake.** macOS is told someone is using the Mac while it's controlled from another computer.
- **Both sides agree who is in control.** A computer that ends control tells the other one in every case, and a computer that restarts or reconnects is always noticed.
- **Cleaner goodbyes.** Quitting from the Dock, logging out, and Linux's quit signal all tell the other computers at once.
- Messages from the Wayland backend now go into the log file.
- Works alongside 0.1.12 and 0.1.13 (protocol 9, still compatible with 7), so computers can update one at a time. The fix for keys pressed by themselves needs the computer with the keyboard updated.

## 0.1.13 (15 November 2026)

Smoother edges, and nothing stays stuck.

- **No lost movement on Wi-Fi.** Each pointer packet also carries the total distance moved so far, so the next packet makes up for one that was lost or arrived early.
- **No jump at the edge.** The pointer lands right at the edge of the next screen, and the movement that took it past the edge carries on there. A short push is needed to go straight back, so the small reversal a hand makes as it stops doesn't bounce it back.
- **Survives Wi-Fi dropouts.** Connections ride out a few seconds of silence instead of dropping and starting over.
- **Nothing stays stuck.** If the other computer goes quiet for 3 seconds, control comes back, and any held keys or buttons are let go.
- **Shutting down lets go.** Windows ends control as the session ends, and Linux and macOS quit cleanly when asked, so a computer being shut down no longer holds the others.
- **Quicker after a pause.** macOS no longer puts DeskMesh into App Nap, and the computer beyond an edge is woken as the pointer nears it.
- Works alongside 0.1.12 (protocol 8, still compatible with 7), so computers can update one at a time.

## 0.1.12 (2 November 2026)

- New look, in light and dark, following the system setting.
- **Self-update**: a signed list of files, checked against a key built into the app. One click to install, nothing installed without asking.
- The window opens properly when DeskMesh started hidden at login.

## 0.1.0 to 0.1.10 (October to November 2026)

Early development versions:

- Keyboard and mouse sharing between Windows and macOS, then Linux on X11 and Wayland (GNOME 45+, KDE Plasma 6.1+).
- Clipboard sync for text, formatted text and images, skipping password-manager entries.
- Discovery on the local network, one-click connecting, and a layout shared by every computer.
- Pass-through from one computer through another to a third.
- Jump shortcuts, a pointer lock for games, pointer speed, scroll direction and Ctrl/Cmd swap settings.
- Installers for Windows, macOS and Linux.
