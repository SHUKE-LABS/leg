# Privacy

Leg for iOS runs the leg coding agent in an emulated Linux guest on your
device. SHUKE LABS runs no server for this app and receives nothing from it.
The app has no analytics, no advertising and no tracking.

## What leaves the device

- **Your provider.** Each turn sends your prompt, the conversation, the images
  you attached and the results of the tools the agent used, which can include
  text from guest files and the names, dates and sizes of videos you let it
  search, to the provider address you set. The provider's own terms and
  privacy policy cover what happens there. An `http://` address sends all of it
  and your API key without encryption.
- **Commands in the guest.** A command that you or the agent runs can use the
  network, such as `wget` or `apk add`.
- **Shortcuts.** After you approve a run, the app passes the text or JSON you
  saw to the Shortcut you registered.
- **Files.** After you choose a folder in the Files picker, the app writes a
  copy there. If the folder belongs to a cloud service, that service gets the
  copy.

## What the app reads, and when

- **Photos.** The guest can search videos and copy one only after you allow
  access to the library. With limited access it sees only the items you
  selected. The app never edits, deletes or shares an item. The photo picker
  needs no library access and gives the app only the image you pick.
- **Files.** The app reads only the file you pick.
- **Pasteboard.** The app reads an image only when you tap **Paste image**; iOS
  asks first.
- **Local network.** iOS asks when your provider address, or a command in the
  guest, names a device on your network.

## What stays on the device

- **API key and provider settings:** in the Keychain, for this device only.
  The app gives the key to the guest in memory while it runs, so programs in
  the guest can read it.
- **Guest files and sessions:** prompts, answers, tool results, attached images
  and everything else in the guest stay in the app container until you delete
  them, reset the guest or remove the app. Device backups include them.
- **Photos you sent in the chat:** the app keeps the name and a small
  thumbnail of each, to show them in the conversation. Device backups include
  them.
- **Shortcut names** you registered: in the app settings.

The device log holds counts and error codes, not prompts, keys, file names or
file contents.

## How to delete it

- **Provider → Clear** deletes the API key and the provider settings.
- **About → Reset guest** deletes every guest file and session, and the names
  and thumbnails of sent photos, at the next start.
- Removing the app deletes the guest and the settings. iOS can keep a Keychain
  item after that, so clear the provider first.

Data already sent to a provider or a Shortcut is not deleted by any of these.

Questions: dev@shukelabs.com
