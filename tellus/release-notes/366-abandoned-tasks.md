### `ActorSystem::terminated` fails instead of pending forever

An actor whose task ends without terminating, most commonly because its runtime shuts down while it
runs, used to leave `ActorSystem::terminated` pending forever when it was the root. Now
`terminated` fails with `TerminatedError::WatchRoot`. Code which awaits `terminated` on another
runtime than the actor system's, or which runs it past a runtime shutdown, now gets that error and
has to handle it. An abandoned actor still sends no terminated signal to its watchers, since none
of the guarantees of a terminated signal holds for it.

Two failures which used to end an actor's task that way are now contained. Without Tokio's time
driver, an actor whose supervision would restart it stops instead and terminates as usual. A panic
payload whose destructor panics is dropped under its own unwind boundary. A host with an idle
timeout, which without the driver kept running but never passivated an entity, now fails its
`init`.
