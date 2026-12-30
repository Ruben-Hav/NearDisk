# Changelog

## Unreleased

- NearDisk can keep all thumbnails on this PC, instead of only preparing them for Windows. Windows throws its own away now and then, and gets them back when you open a folder, without reading the photos and videos again. After updating, they are all made once more.
- Thumbnails of new pictures show up faster. NearDisk now gets the next pictures early in the order that you look at them, such as by date, and all kinds of pictures together. Before, it only went by name and by one kind at a time.
- On some versions of Windows, Explorer didn't find the thumbnails that NearDisk had prepared, and made them again.
- When another device changed a file right after it was saved on the drive, the drive could show the old version for 11 seconds.

## 0.8.0

- Renaming a file is up to 7 times faster, and deleting one takes up to a third less time. NearDisk now asks the NAS for all the steps at once, over a connection of its own. Windows signs in for it, so there is nothing to set up, and if it doesn't work, everything goes through Windows like before. You can turn it off in the window.

## 0.7.1

- With its own connection to the NAS, something that was just made or moved on the drive could be missing for up to 10 seconds in other programs that use the NAS directly, such as through a mapped drive.

## 0.7.0

- NearDisk can have its own connection to the NAS, so that it no longer waits while another program copies something large. Sign in once in the window to get it.
- The window shows who is signed in. Before, it had a checkbox that turned itself off after signing in.
- Programs that read many places of a file at the same time, such as databases, get them faster.

## 0.6.2

- Programs that jump around in a large file, such as databases, get small parts sooner. Before, every small part took a whole block of 256 KB.
- Saving many small files is faster. The final date of a file is looked up after closing it, and whoever uses the file on this PC waits for that.
- A file that is made elsewhere shows its full size right after it is finished. Some NASes only report that a file was made, so that could take 11 seconds.
- Without a cache on disk, files stay in memory for 5 minutes instead of 20 seconds.

## 0.6.1

- NearDisk also starts on a PC that doesn't have the Visual C++ runtime from Microsoft.
- The panel of the icon shows with a color whether everything is fine (green), it is busy (blue), or there is a problem (orange).

## 0.6.0

- Another program can show its status in the same icon and panel. The backup program SteadySync does that from version 2.5.0, so that there is one icon for both.
- The status file moved into `NearDiskCache`, so that backup programs that skip that folder don't copy it over and over.

## 0.5.0

- An icon next to the clock shows whether everything is on the NAS, still being saved, or whether the NAS can't be reached. A click shows the details.
- Windows shows a notification if a file wasn't saved completely. If "do not disturb" is on, you get it afterwards.
- Files give an error when the NAS can't be reached, instead of a copy that may be old.
- A folder is checked for as long as it is open. Before, that only happened when you opened it.
- Saving many small files is faster, because the NAS is asked less.
- A program that empties a file without the right to write to it no longer keeps others out.

## 0.4.0

- You can save, rename and delete on the drive. A program hears that a file is saved once the NAS has it.
- Files that a program is editing are locked on the NAS.
- The window shows files that weren't saved completely because the connection broke.
- The index waits when it is busy. Before, opening a file could fail in rare cases.
- Files added right after a new folder always show up. Before, some only did once you opened the folder.

## 0.3.0

- Thumbnails can be prepared in the background, so that folders show them right away. This is off until you turn it on.
- Thumbnails that still have to be made appear faster, and need less data for raw photos.
- Going through many small files is faster, the first time as well as later.

## 0.2.0

- Files are read ahead in parallel, also the next files in a folder.
- Recently used files are kept on your PC. The limit is in the window.
- Files can be replaced or deleted on the NAS right after they were read. Before, they stayed open there.
- The index moved and is built again once.

## 0.1.0

- Read-only drive with its own index of the network share.
- Settings window and installer.
