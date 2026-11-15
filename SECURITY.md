# Security

DeskMesh lets one computer control another, so security problems matter. Thank you for taking the time to report one.

## Reporting a problem

**Please don't open a public issue for a security problem.** Report it privately through GitHub: on this repository, go to **Security → Report a vulnerability**.

Please include what an attacker could do, the steps to reproduce it, and the DeskMesh version and systems involved. You'll get an answer within a week. Once a fix is released, you'll be credited unless you'd rather not be.

Only the latest release gets security fixes.

## How DeskMesh protects you

- **Encryption.** All traffic between computers uses QUIC with TLS 1.3. Nothing is sent unencrypted.
- **Identity.** Each computer makes its own key the first time it runs. Once two computers are connected, each remembers the other's key and trusts only that key, so another computer can't pose as it.
- **Local only.** DeskMesh only talks to computers on your own network, found by mDNS or added by address. There are no accounts, no cloud service and no telemetry.
- **Updates.** The update list is signed with a key kept offline. The app checks that signature against a public key built into it, and checks each file's size and SHA-256 before installing.
- **Clipboard.** Items that password managers mark as secret are never sent. Each computer chooses whether it sends and accepts copies.

## Known limits

- **Connecting has no code to compare.** When a computer asks to connect, the other one shows a 10-second countdown and connects unless someone clicks Cancel. That keeps setup to one click on computers you own, including ones with no keyboard of their own. It also means that **anyone on the same network who runs DeskMesh can ask to connect to a computer nobody is watching**. The first connection isn't protected against someone in the middle of the network. Use DeskMesh on networks you trust, and use *Forget this computer* under Devices for any computer you don't recognise.
- **Installers aren't signed yet,** so Windows and macOS warn the first time you open them. Download only from the [official releases](https://github.com/almasumdev/deskmesh-downloads/releases).
- A computer in control can type anything on the computer it controls, as with any keyboard. Turn off **Can control this computer** for any computer you don't want to have that.
