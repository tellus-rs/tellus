### Persistence logs name the event stream and the position

An event-sourced actor logs a failed recovery, a failure of `handle` or of a continuation, a failure
to encode, append or apply its events, and a snapshot it discarded or did not save. These events now
carry its persistence ID in the field `persistence_id`, next to `actor_id`, unless `persistence_id`
itself panicked or the error failed to display. Before, they named only the `actor_id`, which is new
with every spawn, so they did not lead to the stream. An event which concerns a position in the
stream carries it too. `seq_no` is the event a replay failed on, and `from_seq_no` the start of a
page whose read failed or whose replay panicked. `next_seq_no` is the position of the first event an
append wrote or would have written, or the position at which a snapshot resumes replay.

Three changes can affect a log query, a filter or an alert. The warning of `NoSnapshots` about a
dropped snapshot named the stream in the field `id`, which is now `persistence_id`. A recovery which
fails to decode an event now logs `event not decodable` in front of the decode error, as in
`event not decodable: payload not decodable: trailing payload bytes`. The error events among those
above now have the target `tellus::persistence::spawn` instead of `tellus::actor_context`. Only the
event of a panic in `persistence_id` and the event `error failed to display` keep the old target.
The warnings of a discarded or unsaved snapshot already had the new one. Update a query, a filter or
an alert which matches on `id`, on the old error text or on the old target. Nothing needs to change
in code using tellus.
