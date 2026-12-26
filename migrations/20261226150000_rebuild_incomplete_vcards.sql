-- Contacts from the web interface were stored with an incomplete vCard: without
-- nickname, photo address and FN, and with raw line breaks in the note. An
-- empty card is built from the fields on each read, and stored on the next edit.
-- They were never served until now. Clients hold the card built from the fields,
-- which stays the same, so the ETag does too.
--
-- A card from a CardDAV client must not be hit. The vCard parser never fills
-- nickname or photo_url and ends a note at the line break, so the first three
-- conditions cannot be true for one. For a missing FN the whole card has to be
-- what the old renderer wrote, with a UID made by the server.
UPDATE carddav.contacts
   SET vcard = ''
 WHERE vcard <> ''
   AND (
        (btrim(nickname) <> '' AND vcard !~* E'(^|\n)([a-z0-9-]+\\.)?NICKNAME[:;]')
     OR (btrim(photo_url) <> '' AND vcard !~* E'(^|\n)([a-z0-9-]+\\.)?PHOTO[:;]')
     OR (btrim(notes, E' \r\n') LIKE E'%\n%' AND position('NOTE:' || notes IN vcard) > 0)
     OR (coalesce(full_name, '') = ''
         AND uid ~ '^[0-9a-f]{8}(-[0-9a-f]{4}){3}-[0-9a-f]{12}@(oxicloud|enoiko)$'
         AND vcard ~ (E'^BEGIN:VCARD\r\nVERSION:3\\.0\r\nUID:' || uid || E'\r\nN:[^\r\n]*;;;\r\n'
                      || E'((EMAIL;TYPE=|TEL;TYPE=|ADR;TYPE=|ORG:|TITLE:|NOTE:|BDAY:)[^\r\n]*\r\n)*'
                      || E'REV:[0-9]{8}T[0-9]{6}Z\r\nEND:VCARD\r\n$'))
   );
