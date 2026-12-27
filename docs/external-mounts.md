# External mounts

External mounts expose files from a provider such as a host directory inside an
OxiCloud drive. Enable the feature with `OXICLOUD_ENABLE_EXTERNAL_MOUNTS=true`,
then configure mounts from **Administration > External Mounts**.

Each mount must be attached to a drive. The mount-root is a normal folder in
that drive, and access to all provider content is inherited from the drive's
membership and roles:

- a mount in a personal drive is visible only to that drive's owner;
- a mount in a shared drive is visible to members who can read the drive;
- mutations additionally require the corresponding drive permission and are
  always rejected when the mount is configured as read-only.

Uploads go straight to the provider. The file appears under its name only once it
is complete, so an upload that breaks off never damages the file that was there.
In the web interface and over the REST API an upload never replaces a file of the
mount: if the name is taken, it is refused. WebDAV and NextCloud clients replace
it, as the protocol demands; with `If-Match` only the version the client knows.
Copies into or out of a mount, and moves across its border, are refused.

A replaced file keeps its permissions, but not setuid and setgid. It keeps its
group if the server may set it, and its owner only if the server runs as root.
A WebDAV lock protects a file only under the spelling it was locked with, also
where the host ignores upper and lower case.

Removing a mount deletes only its OxiCloud mount-root and configuration. It does
not delete the provider's root directory. If files were stored in OxiCloud itself
below the mount, which the mount hid, the folder stays as a normal folder that
shows them; rename it before creating a mount with the same name. Deleting files
or folders *inside* a writable mount is permanent because external mounts do not
use OxiCloud trash.

Mounts created before drive selection was introduced remain attached to their
existing drive, normally the configuring administrator's personal drive. To
make one available through a shared drive, remove it and recreate it with that
shared drive selected; removing the old mount does not remove host content.
