# What's New in Otherdesk

What changed in each version of Otherdesk and what it means for you. The app
shows the newest entry once after it updates, and again from **What's new**
under **This computer**.

---

## Version 0.8.1 - December 25, 2026

### One mouse pointer, not two

A second pointer could show on the other computer's screen, trailing behind yours. Now only one shows. The fix works on the computer you are watching, so update that one.

### Bring your windows to the screen you see

When the other computer has more than one monitor on, the tab at the top of its picture has a new button, **Bring windows here**. It moves the windows from the other monitors to the one you are watching, minimized and maximized ones too.

- It is handy with **Virtual display**, which can start empty.
- Update both computers to see the button.
- To move just one window, drag it to the edge of the picture where the other monitor is and hold it there for a moment.

---

## Version 0.8.0 - December 24, 2026

### Sharp, even when the other monitor is smaller

The other computer can now show itself at this screen's exact size and refresh rate, whatever monitor it has. Under **Advanced**, set **Resolution** to **Virtual display**.

- The other computer needs a driver, on x64 only. Run the new setup there and tick the box that lets it be shown at the exact size of the screen it is watched on. It needs the Otherdesk service too.
- Update both computers. Where the virtual display can't be used, the screen shows as before, and **Connections** says why.

### Choose what the other monitors do

With **Virtual display** on, **Their own monitors** says what happens to the monitors of the computer you are watching.

- **Unchanged** leaves them alone and adds one more, for using both computers at once.
- **Secondary** keeps them on, with the taskbar and new windows on the virtual display.
- **Off** turns them off and puts everything on the virtual display, for when you are away.

### Works through a company proxy

**Over the internet** now goes through the proxy Windows is set to use, and signs in with your Windows account when the proxy asks. It follows a VPN that connects or disconnects.

### Reconnects by itself after a restart

A paired computer that isn't found automatically, such as one across a VPN, now connects again at the last address it had. You no longer have to type the address again.

---

## Version 0.7.0 - December 21, 2026

### Update both computers

Otherdesk 0.7.0 can't connect to older versions. Under **Paired computers**, choose **Update it** if offered, or run the new setup on the other computer. Computers you already paired stay paired.

### Safer pairing and sharing

The two computers now agree on the pairing code in a safer way before showing it. If pairing fails, Otherdesk says why.

- When you unpair a computer or turn sharing off, it stops seeing your screen, and any file it is receiving stops too.
- **Pause screen and file sharing** in the tray icon's menu stops both until you resume. The icon also shows when someone is watching.

### Files on other computers are safer

- Deleting a folder no longer deletes what a link inside it points to.
- A file that changes while you paste it gives an error instead of arriving incomplete or mixed.
- The other computer's drives come back by themselves when the connection does.

### Typing and picture fixes

- Accented capitals such as **Á** and **É** no longer garble the letters you type next.
- Ctrl, Shift and mouse buttons no longer stay held on the other computer.
- **Lossless** stays lossless.
- If the monitor you are watching is unplugged, you see the main one instead.
- The computer you are watching no longer goes to sleep.

### Easier to find what is wrong

- When Otherdesk can't start, its window opens and says why.
- **Connect by address** helps when a computer doesn't show up.
- **Open logs** and **Copy diagnostics** are under **This computer**.

---

## Version 0.6.2 - December 21, 2026

### A still screen at a fixed frame rate uses far less network

When you choose **30**, **60**, **90** or **120** as the **Frame rate (fps)** under **Advanced** and the screen is still, the stream now sends almost nothing, with the picture as sharp as before. On a full HD screen that can be about 14 Mbit/s less at 30 fps and about 40 less at 90. Update the computer you connect to as well: that is where the pictures are made.

---

## Version 0.6.1 - December 20, 2026

### A fixed frame rate stays fixed

When you choose **30**, **60**, **90** or **120** as the **Frame rate (fps)** under **Advanced**, the stream now keeps that rate. Before, it could drop to about 25 at 30 fps, or swing between 40 and 60 at 60 fps, while the screen was still or only a little of it changed. Update the computer you connect to as well: that is where the rate is kept.

---

## Version 0.6.0 - December 20, 2026

### A frame rate that never changes

You can now choose **30**, **60**, **90** or **120** as the **Frame rate (fps)** under **Advanced**, and the stream keeps that rate all the time, even while the screen is still. When something starts moving, it moves at full speed from the first frame. If a computer can't keep up, frames are skipped rather than delayed. This uses more power on both computers; leave it on **Auto** to save energy.

### Auto feels like 0.5.0 again

With **Auto**, the frame rate adapts the way it did in version 0.5.0, which felt smoother. The faster encoder choice and the fix for the stall every few seconds from 0.5.2 stay.

---

## Version 0.5.2 - December 20, 2026

### Motion starts at full speed

When you start scrolling or dragging after the remote screen has been still, on a fast local network, the first frames arrive sooner and without the short hitch that came right after them. With **Smooth** or **Gaming**, or **120** as the **Frame rate limit (fps)** under **Advanced**, motion now starts at the fastest rate your computers can keep up with instead of climbing from 60 fps.

### No more stall every few seconds

During long scrolls or drags, video no longer stops for a tenth of a second from time to time.

### The fast encoder is used more reliably

Computers with a hardware video encoder no longer sometimes stream with the slower software one, which could keep the picture at 40 to 60 fps for minutes.

---

## Version 0.5.1 - December 20, 2026

### A smoother start after a pause

When you open an app after the remote screen has been still, the first moments of the animation are less likely to stutter.

### More evenly spaced frames

When you scroll or drag a window, Otherdesk avoids unnecessary gaps between frames, so motion looks steadier.

---

## Version 0.5.0 - December 20, 2026

### Update both computers

Otherdesk 0.5.0 can't share with older versions. Under **Paired computers**, choose **Update it** if offered, or run the new setup on the other computer.

### Choose a video profile

Under **Screen & streaming**, leave **Video profile** on **Automatic** or choose **Productivity** for sharp text, **Smooth** for motion or **Gaming** for less video delay. To control a game with your keyboard and mouse, you still click **Game** in the viewer.

### Fine-tune the picture

Open **Advanced** to set a frame rate limit, choose how much color detail to keep or turn off **Hardware acceleration** to troubleshoot video. The 90 and 120 fps limits need support on both computers and displays.

### See what's slowing the picture down

While a screen is streaming, open **Details** under **Connections**. You can compare the target frame rate with what you see and check whether either computer is using software to process the video.

---

## Version 0.4.0 - December 19, 2026

### Keep text sharp as the connection changes

Choose **Auto** under **Screen & streaming** to let Otherdesk adjust the frame rate to reduce delay. Turn on **Prefer smoother motion** if you want smoother movement even when some detail is lost.

### Play with the keyboard and mouse

Click **Game** in the top bar to hold keys and turn the camera without hitting the screen edge. Press **F8** to release the mouse and type normally again.

### Keep an eye on the connection

Click **Stats** to see delay, data rate and frame rate in the corner. The numbers fade when you move the pointer near them.

### Drag between remote monitors

Drag a window or file to the edge where two monitors meet. Pause there briefly, then keep dragging on the next monitor.

### Switch back to the local network

When both computers are on the same network again, Otherdesk switches back automatically.

---

## Version 0.3.3 - December 17, 2026

### See how good the connection is

Next to **Connected**, each paired computer now shows how good its connection to this one is: **Excellent**, **Good**, **Fair** or **Poor**, with four bars. While you watch another computer's screen, the bar at the top of the screen shows it too.

### The numbers, if you want them

Under **Screen & streaming**, the new **Connections** section shows how many milliseconds a message takes to each connected computer and back. While a computer's screen shows here, it also shows what its stream carries: megabits a second, pictures a second, size and codec.

### A hint when the connection can't keep up

When the connection is **Fair** or **Poor** and the streaming quality is set to the highest, **Connections** suggests **Balanced** or **Data saver**, which may keep the picture smoother.

---

## Version 0.3.2 - December 17, 2026

### Your computers find each other from afar

Two paired computers on different networks now find each other over the internet by themselves. They no longer need to share a network once more after updating: turn on **Over the internet** under **This computer** on each of them, and they connect.

### What each computer needs

Both need this version, with **Over the internet** on and the same choice on each: **Public servers**, or the same address under **Your own relay**. Until the other one is ready, its line under **Paired computers** says it is being looked for.

---

## Version 0.3.1 - December 17, 2026

### Reach your computers on other networks

Reaching a paired computer from another network now has a switch in the app: **Over the internet**, under **This computer**. Turn it on on each of your computers. Until now only a command turned it on, so computers on different networks didn't see each other.

### Choose how they meet

**Public servers** needs nothing set up: they belong to number 0, the makers of what Otherdesk uses to cross the internet, and are meant for trying it out. With **Your own relay**, type the address of a relay server you run, like relay.example.com, and choose **Use this relay**. Use the same one on each computer.

### See whether it's working

A line under the setting says when this computer is connected, or which server it can't reach. Under **Paired computers**, Otherdesk now says why a computer on another network isn't reached, and **Turn on…** takes you to the setting.

### Connect them on the same network once

Computers you paired before this version need to meet on the same network once more, after both have updated: that's when each tells the other how to be reached from afar. From then on it doesn't matter which one you turn on first.

---

## Version 0.3.0 - December 14, 2026

### Hear the other computer

While a paired computer's screen shows here, what plays on its speakers now plays on this computer too, in step with the picture. Videos, calls and alerts on that computer sound as if you were sitting at it.

### Turn the sound on and off

The **Sound** button at the top of their screen turns it on and off. **Play their sound here** under **Screen & streaming** does the same. Sound stops by itself when you switch to another desktop.

### Keep a computer's sound to itself

On a computer you don't want heard, turn off **Let them hear this computer's sound** under **Screen & streaming**. Its screen still shows on your other computers, in silence.

### Both computers need this version

A paired computer on an older version still shows its screen, without sound. Choose **Update it** next to it under **Paired computers** to bring it to this version.

---

## Version 0.2.0 - December 8, 2026

### Your paired computers, from anywhere

When a paired computer isn't on your network, Otherdesk now reaches it over the internet. Pair once on the same network; after that the clipboard, files, drives and screens work the same from home, the office or a hotspot.

### See how each computer is reached

Under **Paired computers**, a connected computer says whether it's on the **Local network** or on the internet, directly or through the relay.

### Update a paired computer from here

Choose **Update it** next to a paired computer to bring it to the newest Otherdesk, even one on another version that can't connect anymore. With the Otherdesk service it updates by itself, with nobody there. A computer still on 0.1.0 has to be updated there one last time.

### Wake up tells you how it went

**Wake up** shows **Waking up…** until the computer connects, and **Didn't wake up** if it doesn't. Waking only works from the computer's own network, so away from it the app says so instead.

---

## Version 0.1.0 - December 8, 2026

### Another computer on a virtual desktop

Make a virtual desktop for a paired computer and switching to it with Ctrl+Win+→ shows that computer's screen, full size, with your mouse and keyboard working on it. Switch back and you are on your own computer again.

### Copy on one, paste on the other

Text, images, files and folders you copy on one computer can be pasted on the other. Files are sent when you paste them, and you can set a size limit under **Clipboard**.

### Their files in Explorer

A paired computer's drives show in Explorer next to This PC, as disks. Each computer decides: turn on **Let paired computers open this computer's files** under **Files** on the computer whose files they are.

### Locked, asleep or asking for an administrator

With the Otherdesk service, paired computers can use this one on the lock and sign-in screens and on administrator prompts. A paired computer that is asleep can be woken up from **Overview**.

### Updates by itself

Otherdesk looks for a newer version by itself and downloads it in the background. When it's ready, choose **Restart to update**. You can also look under **This computer**, in **Updates**.

---
