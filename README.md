# Viewfinder

A free webcam app that turns a Canon EOS Rebel T3 into a Windows 11 webcam, a camera Canon's EOS Webcam Utility leaves out. It also takes other EOS and PowerShot bodies, live view from Nikon, Sony, Fujifilm, Panasonic, Olympus, and Sigma bodies, network cameras, and ordinary webcams. Zoom, Teams, Google Meet, Discord, OBS, and your browser all see it as a camera.

**[Download Viewfinder.zip](https://github.com/SomethingObvious/viewfinder/releases/latest/download/Viewfinder.zip)** for Windows 11, or see [the website](https://somethingobvious.github.io/viewfinder/).

![The Viewfinder window with what call apps get across most of it, the camera original beside that, and the frame budget, histogram, and processing settings](docs/img/window.webp)

## What It Does

* Drives the camera over USB with Canon's own commands, at about 28 fps of live view on a T3.
* Keeps exposure steady and sets white balance by your skin, so a lamp turning on doesn't turn you orange.
* Focuses on the biggest face, keeps it sharp when you lean in or sit back, and puts the lens back where it was when the camera comes on.
* Cleans each frame with NVIDIA's VideoSuperRes noise reduction and super resolution on RTX cards, and sharpens on the CPU without one.
* Takes any picture format Windows can decode from a webcam, and lets you pick its picture size and change its exposure, focus, white balance, and other controls.
* Reads cameras that only DirectShow lists, such as OBS Virtual Camera and older capture cards, as long as their driver is 64-bit.
* Reads a network camera over RTSP with H.264 or H.265, or over HTTP as MJPEG or snapshots, with a login if it needs one.
* Rotates the picture in quarter turns for a camera on its side or upside down.
* Fills in stuck pixels on an older sensor.
* Sends apps an even 30 fps, filling a frame the camera missed with the last one.
* Adjusts exposure, contrast, colour, and more, with Auto Adjust to set them in one press and three presets to switch between.
* Freezes or hides the picture apps get, and saves a photo of it as a PNG. Apps can get a picture you choose while the camera is hidden.
* Hides the camera with Ctrl+Alt+H and runs autofocus with Ctrl+Alt+F, even while another app is in front. You can change those keys, or add ones that freeze the picture and take a photo.

![The focus settings with Autofocus, Always Focus and Remember Focus turned on](docs/img/focus.webp)

## Cameras

The Rebel T3 is the only body Viewfinder has been used on so far. The Nikon, Sony, Fujifilm, Panasonic, Olympus, Sigma, and older PowerShot drivers follow the commands gPhoto2 documents, and they pass tests against a scripted camera. Network cameras and webcam controls have only been tested against stand-ins too. If yours does not work, open an issue with its model and what Setup says.

## Install

1. Download [Viewfinder.zip](https://github.com/SomethingObvious/viewfinder/releases/latest/download/Viewfinder.zip) and unzip the whole thing into a folder.
2. Open `viewfinder.exe` in that folder. The app isn't signed, so if Windows says it protected your PC, choose More Info and then Run Anyway. Setup opens and checks each part by itself.
3. Press Install. Windows asks for permission, and then Viewfinder copies itself to Program Files, adds its camera to Windows and opens again from there.
4. With an NVIDIA RTX card, press Download to get NVIDIA's Video Effects (about 436 MB), then Restart Viewfinder.
5. Turn the camera on with the mode dial on P, Tv, Av or M, and plug it in over USB. Quit EOS Utility if it opens, since only one program can use the camera at a time.

Then pick Viewfinder in your call app's camera list. Setup stays in General if anything changes later. The camera stays in that list while Viewfinder is closed and shows dark grey until it opens again.

Windows lets only one app use a camera at a time. To have a call and OBS both use Viewfinder, open Settings, then Bluetooth & Devices, Cameras, Viewfinder and Advanced Camera Options, and turn on Allow Multiple Apps to Use Camera at the Same Time. Windows remembers that for as long as Viewfinder is installed.

![Setup checking the virtual camera, the camera, other programs, the mode dial and NVIDIA's Video Effects](docs/img/setup.webp)

To update, quit Viewfinder from the tray, unzip the new release and open it. Setup offers Install again, which replaces the old copy. To remove it, run this from an administrator PowerShell:

```powershell
& "$env:ProgramFiles\Viewfinder Webcam\install.ps1" -Uninstall
```

## Building It

```powershell
cargo build --release
.\scripts\install.ps1
```

The second line needs an administrator PowerShell, and `.\scripts\lint.ps1` runs every check.

## Licence

Viewfinder is under the [MIT licence](LICENSE). The Archivo fonts are under the [SIL Open Font License](crates/app/assets/fonts/OFL.txt), and NVIDIA's Video Effects come from NVIDIA under their own licence. Viewfinder isn't affiliated with Canon, Nikon, Sony, Fujifilm, Panasonic, Olympus, Sigma, or NVIDIA.
