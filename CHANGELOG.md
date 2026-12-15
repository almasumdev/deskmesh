# Changelog

All notable changes to DeskMesh. Versions follow [semantic versioning](https://semver.org) while in 0.x: a new minor version may need every computer updated, and a patch version never does.

## 0.1.40 (15 December 2026)

- **DeskMesh opens again by itself after an update on a Mac.** macOS refused to start the new version when the old one started it directly, so after updating nothing came back until DeskMesh was opened by hand. The new version now starts the way Finder starts it. If the old version hasn't closed a few seconds after installing, as happened when it had started at login with no window, it now closes by itself and starts the new one. This takes effect from the update after this one, since the version doing the update is the one that restarts.
- Works with 0.1.14 and newer (protocol 16, unchanged).

## 0.1.39 (14 December 2026)

- **Pairing is safer with prompts on.** While prompts for Claude Code are on, a computer only connects when someone clicks Connect now; the countdown no longer lets it in by itself. Pairing an already paired computer again keeps the permissions you set for it.
- **Fewer ways to lose the pointer or the mouse button.** The jump shortcut waits until the mouse button is let go. Coming back from another computer lands on the edge that computer names, also after a jump. A lock made on another computer ends when the pointer comes home. A Watch window picture is refused when the other computer can't take input, as screens already were.
- **Input capture recovers by itself.** On Windows, hooks that Windows removed are put back within a second or two. On a Mac, a capture the system turned off is noticed. On Linux (Wayland), deactivation without a number counts, held keys stop repeating when the desktop takes input back, and a failed hand-back restarts the session.
- **Network.** Reconnecting is no longer blocked when another computer answers at an old address. Copied items are taken two at a time, and not at all from a computer that may not send them. A connection that says nothing for 5 seconds is closed. Why reconnecting fails now goes in the log.
- **Settings.** A settings file that can't be read is kept as settings.toml.bad and the defaults are used. Settings and prompt settings are saved through a temporary file. The prompt bridge on this computer limits connections and how long a request may take. A cancelled update download stops at once.
- Works with 0.1.14 and newer (protocol 16, unchanged).

## 0.1.38 (14 December 2026)

- **Prompts can go into a Claude Code chat open on another computer.** Claude gets a new tool, open_chats, that lists the chats open in windows on another computer, and ask_claude can now type a prompt into one of them (mode open). It shows in that chat, where its person can see it, as a message from another Claude, and the chat's answer comes back. It all goes over your own network: it works with no internet between the computers and with each computer signed in to a different Claude account (Claude itself still needs the internet to answer). It needs Claude Code 2.1.224 or newer on the computer with the chat, and one chat started after updating.
- **The pointer can't get stuck on the far side of a computer that isn't connected.** With three computers in a row and the one in control not connected to the last, moving back towards it left the pointer held at the middle computer's edge with no way back. It now comes home, saying the next computer isn't connected. Moving the other way, it stays where it is, as before.
- Works with 0.1.14 and newer (protocol 16, compatible with 9). Prompts into open chats need 0.1.38 on both computers; the other prompts work with 0.1.34 and newer.

## 0.1.37 (14 December 2026)

0.1.35 and 0.1.36 were not published: their Linux builds never finished. Everything planned for them is here.

- **On Linux, stopping a prompt stops only that prompt.** DeskMesh stopped Claude Code, and what it started, with the system's `kill` command. On a Linux build machine that took down far more than the one prompt. In 0.1.34 this could only happen when a prompt ran for an hour or DeskMesh quit while one was running. DeskMesh now asks the system directly, for that one group of programs only.
- **Prompts work with older Claude Code.** One that doesn't know `--permission-prompts` answered nothing; it is now run again without it, and still refuses on its own whatever needs someone to allow it.
- **Prompts between computers no longer slow down the pointer.** Claude Code answering a prompt from another computer now runs at low priority, along with everything it starts, so the keyboard and mouse always come first. Before, a prompt starting up could make the pointer jump back out when moving onto that computer.
- **Carrying on an old conversation is surer.** Claude Code finds a conversation again only from the folder it worked in, so a prompt for one now always runs there. A conversation that isn't on that computer, or whose folder is gone, gets a clear answer instead of a confusing failure, and so does a new conversation in a folder that doesn't exist.
- **A conversation open in a window is left alone.** Carrying on a conversation that changed in the last two minutes, other than by a prompt from another computer, is refused with a pointer to working in a copy, so two can't write one conversation at once. Carrying on straight after an earlier prompt, or after working in a copy, still works.
- **A prompt can't get stuck.** Something Claude Code started that kept running after it finished, a tool server say, could hold the answer back for good and block that conversation. The answer now comes anyway, and on Mac and Linux what was left running is stopped.
- Folders can be written as `~/projects/app` or relative to home, a blank one means the one set on that computer, and `claude = "claude"` in agent.toml is looked up on the path.
- The list of conversations says how many minutes ago each changed.
- `deskmesh agent status` starts Claude Code once to show it really runs, with its version, and gives up after 20 seconds.
- Ready for more assistants than Claude Code later: what is particular to Claude Code is now kept on its own.
- Works with 0.1.14 and newer (protocol 15, compatible with 9). Prompts work with 0.1.34 and newer.

## 0.1.34 (14 December 2026)

- **Prompts between computers now arrive.** In 0.1.33 the part of DeskMesh that handles the keyboard and mouse kept prompts for Claude to itself and dropped them, so asking another computer's Claude timed out with no answer. They now reach Claude on the other computer, and the answer comes back.
- Choosing a computer by the start of its ID works in any letter case.
- A copy of DeskMesh started without sharing for testing no longer restarts itself every two seconds.
- Works with 0.1.14 and newer (protocol 15, compatible with 9). Every computer that sends or takes prompts needs 0.1.34.

## 0.1.33 (14 December 2026)

- **Claude Code on one computer can hand prompts to Claude Code on another.** Add DeskMesh to Claude Code once on each computer, and Claude gets tools to see your other computers and their conversations, send a prompt to one, and get the answer back. The Claude on the other side has the same tools, so it can ask back. No copying prompts between computers.
  - A prompt can start a new conversation in a folder, carry on one, or work in a copy of one that's open in a window, with all its history, leaving the window alone.
  - It runs with that folder's own Claude Code permission settings. Anything that would need someone to click Allow is refused, never left waiting.
  - Off until you turn it on, on each computer that should take prompts: `deskmesh agent on "<folder>"`. That also prints the one line that adds DeskMesh to Claude Code there.
  - Prompts go only between your paired computers, over DeskMesh's own encrypted connection, and are never written to the log.
- Works with 0.1.14 and newer (protocol 15, compatible with 9). Prompts only go between computers on 0.1.33 or newer.

## 0.1.32 (14 December 2026)

- **Watching works where a firewall stopped the pictures.** Watching another computer could end at once with "Couldn't open a connection for the pictures: timed out", in any direction. The pictures go on a connection of their own, and a firewall that only lets in what it has already seen (Windows on a network it calls public, or macOS after an update until DeskMesh may use the local network again) dropped it. If that connection gets no answer within half a second, DeskMesh now also tries from the same place as the connection already open between the two computers, which those firewalls let through. One lost packet doesn't count as a firewall, and after ten minutes the pictures' own connection gets another chance.
- **Watching holds steady for longer.** A reply from the watching computer could be cut in half when a picture went out at the same moment, and the rest was then misread, so a Watch could stall or end. Replies are now read whole.
- **Stopping a Watch always lets go of it.** Stopping at the wrong moment could leave the picture encoder waiting for ever, and a Watch whose capture failed to restart after a quality change left helpers running.
- **The log says when the system refuses to send DeskMesh's network packets,** at most once a minute for the same trouble, to tell a blocked computer from a quiet network.
- Works with 0.1.14 and newer (protocol 14, compatible with 9). Only the computer being watched needs this version for the firewall fix.

## 0.1.31 (13 December 2026)

- **Windows: typing reaches the other computers while a DeskMesh window is in front.** With the main window or a Watch window active on Windows, the pointer crossed but keys stayed behind: the window toolkit signed DeskMesh up for raw keyboard input, and Windows then skips DeskMesh's own key hook while one of its windows is in front. DeskMesh now signs that off as it starts.
- **Windows: updating works when DeskMesh was started by its own updater.** "The update didn't finish" came from Windows refusing to start the installer ("The request is not supported"), because the app passed on console handles it had been given that were no longer valid. Programs DeskMesh starts no longer get them. This fix takes effect from the next update after this one, so 0.1.30 on Windows may need this version installed by hand.
- **A Watch that can't open its picture connection says where it tried,** to tell a firewall from a network problem.
- Works with 0.1.14 and newer (protocol 14, compatible with 9).

## 0.1.30 (13 December 2026)

- **The full-screen Watch bar holds still.** Pointing at one of its buttons counted as leaving the bar, so it slid away under the click and came back. It now stays while the pointer is anywhere on it or in one of its menus, and goes a moment after the pointer leaves.
- **Leaving full screen gives the Watch window its size back.** On the Mac it came back a little smaller each time.
- **Typing while watching: the log now counts key presses.** When control ends, each computer writes how many key presses it sent, received and typed (only the number, never which keys), to find where typing goes missing while a Watch window is open.
- **Test copies of DeskMesh leave the installed one alone.** A copy started from a build folder or with its own settings folder no longer takes over the login item.
- Works with 0.1.14 and newer (protocol 14, compatible with 9).

## 0.1.29 (13 December 2026)

- **Windows: DeskMesh starts again.** 0.1.28 didn't open on Windows ("The procedure entry point GetWindowSubclass could not be located"): keeping the Watch window's shape used a Windows function only offered to programs that ask for the newer system controls. It now uses one every Windows has, and every release is started on Windows before it's published.
- **Linux computers show their screens on the Watch page** with a Watch button, like any other computer, instead of an "Ask" button. Its desktop asks there, once, when one is watched.
- **Watch is written to the log** on both computers: asking, being asked, the picture starting, and why a watch ended. If watching shows nothing, the logs now say why.
- Works with 0.1.14 and newer (protocol 14, compatible with 9).

## 0.1.28 (13 December 2026)

The Watch window, redone: only for watching, with zoom.

- **Just watching.** The Watch window no longer takes the pointer or keyboard when you move over it. To use the other computer, move your pointer onto it as usual; the window shows what you do there. This also stops keys going astray while a Watch window is open.
- **Zoom.** − and + in the bar, or Ctrl and scroll, or pinch: Fit, Actual size, 125%, 150%, 200% and 300%. Drag the picture to look around. A small map in the corner shows where you are.
- **Follow its pointer.** When zoomed, the view moves with the other computer's pointer, so the computer watching needs no mouse of its own. Needs 0.1.28 on the computer being watched.
- **Keeps its shape.** Resizing the window keeps the other screen's proportions, so there are no black bars.
- **A tidier bar.** Name and screen on the left, zoom, quality, keep on top and full screen on the right. In a small window, quality and keep on top move into a "⋯" menu.
- Works with 0.1.14 and newer (protocol 14, compatible with 9).

## 0.1.27 (13 December 2026)

Linux on Wayland: fixes from the first real Watch test.

- **A watched window comes at its own size.** On GNOME, a single window arrived inside a screen-sized picture with black around it. The picture is now cut to the window, and follows it when it's resized.
- **The share question stays answered.** DeskMesh started from another app's terminal and DeskMesh started from the menu shared one remembered answer, though GNOME keeps one per app, so each made the other ask again. Each now keeps its own.
- Works with 0.1.14 and newer (protocol 13, compatible with 9).

## 0.1.26 (13 December 2026)

Watch, finished: single windows work like screens, on every system.

- **Use a watched window like a screen.** With View only off, moving the pointer onto a watched window puts it in that window on the other computer, at the same spot, even after the window moves. Leaving the window brings the pointer back beside the picture.
- **A closed window says so.** When a watched window closes, the Watch window tells you instead of keeping the last picture.
- **Linux: single windows.** On X11, every app window is listed and can be watched, even behind other windows. On Wayland, "Pick a window…" lets you choose one in the desktop's own dialog, once.
- **Watching from Linux on Wayland.** DeskMesh can't follow the pointer on a Wayland desktop, so the Watch window itself now sends the pointer, clicks, scrolling and keys to the computer it shows while you use it. Keys held when you leave the window are let go.
- Pointing into a watched window, and controlling from Wayland, need 0.1.26 on both computers; watching works with 0.1.24. Everything else works with 0.1.14 and newer (protocol 13, compatible with 9).

## 0.1.24 (13 December 2026)

Watch: see another computer's screen, and use it, in a window.

- **Watch.** Each other computer in the tray panel has a Watch button, and the new Watch page lists every screen and window of every computer with one. The picture opens in its own window: move it, resize it, keep it on top, or go full screen. Quality offers Auto, Sharpest, Balanced and Smoothest, at 15, 30 or 60 pictures a second, with the delay, frame rate and speed shown in a corner.
- **Use it like a screen.** With View only off, moving the pointer onto a watched screen puts it on that computer, at the same spot, and keys and clicks go there. Going past the edge of its screen brings the pointer back beside the picture. A watched single window is view only for now.
- **The pointer comes first.** Pictures travel on a connection of their own, behind the pointer, and only one or two are ever on the way: on busy Wi-Fi the picture slows down, the pointer doesn't. Auto quality gives way as soon as the network slows.
- **Light on the computer being watched.** Macs and Windows PCs compress the picture with their video hardware where they can.
- **macOS asks once** for the Screen Recording permission the first time the Mac is watched. **Linux on Wayland asks once** which screens may be shared, and remembers. Linux computers share whole screens; single windows come later.
- **The tray panel looks as designed**: each computer's state under its name, the computer in use highlighted, and rounded corners on macOS and Windows 11.
- **Linux needs Ubuntu 24.04 or newer** (or another system as recent, with glibc 2.39), for PipeWire.
- Watching needs 0.1.24 on both computers. Everything else works with 0.1.14 and newer (protocol 12, compatible with 9).

## 0.1.22 (9 December 2026)

The tray panel on Linux.

- **Linux: the panel opens under the tray icon.** On Wayland no app may place its own window, so the panel landed wherever the desktop put it. Where the desktop can run X11 apps, as GNOME and KDE do, DeskMesh now draws the panel that way, under the icon and on top. Please tell us whether it closes when you click elsewhere on your desktop.
- **Linux: the menu has the panel's contents.** Where the panel can't be shown, one click opens the tray menu instead, and it now lists sharing, each computer and what it is doing, any update, Open and Quit. A right click opens it everywhere.
- Works with 0.1.14 and newer (protocol 11, compatible with 9).

## 0.1.21 (9 December 2026)

DeskMesh stays in memory.

- **No waiting on swap.** On a computer short of memory, the system moved most of DeskMesh out of RAM while it rested, and the pointer stalled each time it was fetched back. DeskMesh now keeps the memory it uses in RAM: on macOS it locks its own pages, on Windows it keeps 128 MB set aside and runs above normal priority, and on Linux it locks everything where the system allows it. It needs about 120 MB. The log says what was held.
- Works with 0.1.14 and newer (protocol 11, compatible with 9).

## 0.1.20 (9 December 2026)

No more stuck Control on the Mac.

- **Clicks on the Mac are plain clicks again.** Sometimes macOS kept Control as held after it was let go, so every left click on the Mac opened the context menu, as a Control-click does, until a key was pressed. Clicks, moves and scrolls now carry exactly the keys held on the computer in use. A deliberate Control-click still works, and Caps Lock is left as it is.
- Works with 0.1.14 and newer (protocol 11, compatible with 9).

## 0.1.19 (8 December 2026)

Less lag on a busy Mac.

- **DeskMesh skips the Mac's Wi-Fi queue.** While another app on the Mac uploaded, DeskMesh's packets waited behind it, up to more than a second, and the pointer lagged. DeskMesh now asks macOS to send them in its low-delay lane, the one calls use; on the same Wi-Fi they took 3 ms instead of 200. The log notes "fast Wi-Fi lane on" at start.
- Works with 0.1.14 and newer (protocol 11, compatible with 9).

## 0.1.18 (8 December 2026)

Two fixes to 0.1.17.

- **The tray panel fits its content.** On macOS the panel opened much taller than its content, with everything spread apart. It is now exactly as tall as what it shows.
- **Update now shows again after an update.** If a newer version was found while the "Updated to version …" note was still showing, the About page only offered Check now. It now offers Update now.
- Works with 0.1.14 and newer (protocol 11, compatible with 9).

## 0.1.17 (8 December 2026)

The screens line up at real size, and the tray icon opens a small panel.

- **The pointer crosses at the same real height.** Each computer now tells the others how big its screen really is, and a crossing lands at the same height on the next screen, as between two screens of one computer. Before, a small screen beside a big one was stretched over its whole edge.
- **Layout at real size.** The Layout page draws every screen at its real size. Drag a screen up or down to line it up with your desk; it snaps where tops, middles or bottoms line up. Blue marks show where the pointer crosses. Moving a screen to another place starts it level again.
- **Pick a screen's size.** A computer that doesn't report its screen size, such as a Linux laptop on Wayland, gets a size to pick on the Layout page. The pointer then moves the same distance there as everywhere else.
- **One click on the tray icon** opens a small panel beside it: sharing on or off, who is using which computer, your computers, an update button when one is ready, and Open and Quit. It closes when you click elsewhere. A right click still shows the short menu.
- Updates are now signed and published by the release workflow itself.
- Works with 0.1.14 and newer (protocol 11, compatible with 9). Older versions ignore the new size and slide messages, and crossings with them stretch end to end as before.

## 0.1.16 (8 December 2026)

No hold at the edge, and nothing lost on the way back.

- **No sticking at an edge.** With no pause at edges chosen in Settings, a push straight back crosses at once, as it does between two screens on one computer. Before, a small push back was held at the edge after each crossing.
- **Movement on the way back isn't lost.** Movement made while the pointer was being handed back now carries on where it lands, so a slow moment on the network no longer shows as a jump.
- **No flash at the old spot.** A computer the pointer moves to puts its pointer in place before showing it.
- **Late packets are ignored.** Pointer packets that arrive after the pointer has left no longer nudge it.
- **A computer that can't move its pointer says so.** If DeskMesh can't move the pointer on a computer yet, that computer refuses control instead of taking it and doing nothing, and keeps trying in the background.
- **Linux: new monitors are seen at once.** On Wayland, a monitor plugged in or removed is picked up without restarting DeskMesh, and the pointer is placed on the right one.
- **macOS: menu bar only.** DeskMesh no longer shows in the Dock, and its window comes to the front when opened.
- **"Bring control back here" is gone from the tray menu.** It only worked when the pointer was already on that computer.
- Works with 0.1.14 and 0.1.15 (protocol 10).

## 0.1.15 (8 December 2026)

All the screens are one surface: crossing an edge loses no movement, either way.

- **Leaving a computer no longer drops movement.** The movement that took the pointer out through an edge used to be thrown away, so the pointer always landed right at the edge of the next screen, however fast the hand was going. It now carries on by exactly that much, as it already did on the way in.
- **No more quarter-second hold after crossing.** With no pause at edges chosen in Settings, nothing keeps the pointer on the screen it just reached. Before, it was held there for 250 ms and whatever the hand did in that time was lost.
- **The push to go straight back costs nothing.** Right after a crossing, a small push back is still held at the edge, so a hand coming to rest doesn't send the pointer back. That push is no longer lost: moving on again undoes it first, and pushing through carries it across.
- **Windows: correct movement at a screen edge.** Movement against an edge was measured as the change in speed, not the movement: nothing at a steady push, and backwards as the hand slowed down. For a moment after each crossing that went to the other computer.
- **Windows and Linux (X11): no pointer flash.** The pointer is hidden before it is moved out of the way, and put where it lands before it is shown again.
- **The same hand movement covers the same distance on every screen.** Movement is now matched by each screen's real size where the display reports it (macOS, Windows, Linux on X11), not only by the system's scaling. A screen that doesn't say, or says something unbelievable, is matched by scaling as before. Pointer speed in Settings still applies on top.
- **A busy computer keeps the pointer moving.** The threads the pointer and keys pass through now run ahead of ordinary work on macOS and Windows, and slow system calls were moved off them. Windows is asked for 1 ms timers.
- **Stalls explain themselves.** A "network stall" line in the log now says whether this computer was held up itself, whether a Mac is short of memory, and how the link is doing.
- Needs 0.1.14 or newer on the other computers (protocol 10, compatible with 9). 0.1.14 moved a message in the list, which broke scrolling and clicking between it and older versions, so those are now asked to update.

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
- Protocol 9. Scrolling and clicking don't work between this version and 0.1.13 or older, though this version said they would: update every computer.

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
