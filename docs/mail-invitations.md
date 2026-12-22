# Invitation support in Mail

See the [Mail controls](usage.md#mail) for reviewing and answering an invitation.
Mail handles invitations received by email. It does not sync events with a calendar server.

## What can be answered

Mail examines inline and attached `text/calendar` parts. A reply requires one
calendar part with one event, matching MIME and calendar `REQUEST` methods,
a UID, a UTC timestamp, a title, a supported start time and an attendee.
Mail accepts one organizer with a simple mail address matching the sole From
address. This comparison cannot authenticate the sender. Verify unexpected
requests independently, especially before confirming an alias.

| Incoming data | Handling |
| --- | --- |
| UTC or numeric offset | Show the supplied time. Encode numeric offsets as UTC in the reply. |
| All-day dates | Preserve dates. The end date is the first day outside the event. |
| Named zone without a definition | Convert unambiguous single events to UTC using bundled IANA data. |
| Embedded time zone | Support one fixed standard offset or two complementary annual transitions. |
| Simple recurring request | Reply for the series. Mail does not expand a list of occurrences. |
| Request with a recurrence ID | Reply for the specified instance and preserve its original recurrence ID. |
| Cancellation or another attendee's reply | Show the method and available details without response controls. |

Annual zone transitions must use the first through fourth or last through
fourth-last weekday of a month. Mail refuses ambiguous or nonexistent times.
Unknown zone names remain visible. Mail does not infer the user's local time.

Simple series use daily, weekly, monthly or yearly frequency. Supported
modifiers include interval, count or end, plain weekdays and week start.
Extra dates, exclusions, range changes, floating times, duration-based ends,
multiple events and unsupported zone definitions require manual handling.

Files identified only by an `.ics` filename are read-only. Forwarded messages
inside message attachments cannot supply reply targets. Malformed or oversized
data may only show an export hint. Limits include 256 KiB of decoded calendar
data, 2,048 unfolded lines, 8 KiB per line and 100 attendees.

## What is sent

The [iTIP reply](https://www.rfc-editor.org/rfc/rfc5546.html#section-3.2.3)
includes the UID, revision, organizer, current UTC timestamp, event times,
title and one attendee's participation status. An explicit alias uses
`SENT-BY`. The reply preserves supported zone definitions and instance IDs.
Mail ignores the message's Reply-To for this action. It omits descriptions,
alarms, external attachments and other attendees.

Mail carries the reply in an [iMIP calendar part](https://www.rfc-editor.org/rfc/rfc6047.html#section-2.4)
with method `REPLY`. It [folds content lines](https://www.rfc-editor.org/rfc/rfc5545.html#section-3.1)
at UTF-8 character boundaries and uses CRLF line endings.

## Local state

Mail compares revisions it has seen in the reader. It stores up to 1,024
encrypted records alongside the vault, including the receiving identity,
organizer, UID, instance, sequence and timestamp. A response also records the
sending identity, attendee, choice, outbox ID and delivery state.

An observed update or cancellation can block a queued reply before SMTP.
Unopened updates may still be unknown. A reply already submitted to SMTP
cannot be recalled. An SMTP acceptance and a successful Sent copy are separate results.
