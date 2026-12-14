## Errors

### blocked

{app} is off limits: {why}.
Next: do this step another way, or ask the user to handle it directly.

### foreground

{app} could not take the foreground: {why}.
Next: keep working in the background where you can, or ask the user to close what holds the foreground, then call `foreground` again.

### stopped

Computer use was stopped by the user.
Next: stop driving apps and report what finished and what remains.

### person

{what} is off limits: {why}.
Next: stop and ask the user to enter it directly in the app.

### unknown-app

No app matches “{app}”. {apps}
Next: use an exact ID from `await computer.listApps()` (pass `{ installed: true }` to include launchers). For a closed app, `await computer.getApp(name).open()` also checks installed apps.

### unknown-ref

{ref} is not from a recent read in this session, or it is too old.
Next: read the app again and use a ref from that read.

### mixed

A batch acts in one app, and {ref} belongs to another.
Next: send one batch per app.

### key

{why}.
Next: use an element action instead, or ask the user to press that shortcut.

### invalid

Invalid action arguments: {message}
Next: correct the arguments and try again.

### incomplete-wait

Could not establish absence within {ms} ms because the observed UI was incomplete.
Next: read the specific dialog or control. Do not assume the text is gone.

### timeout

The text condition was not met within {ms} ms.
Next: read the app to see its current state.

### failed

The action failed: {message}
Next: read the app to inspect its current state before retrying.

### restart

{app} started while desktop accessibility was off, so it has no accessibility tree until it restarts.
Next: screenshots still work. On a shared display, coordinate clicks require foreground() and permission to take focus. Otherwise ask the user to save their work and reopen {app}.

### revoked

Computer control in {app} was withdrawn before this step (user stop or Escape).
Next: stop driving {app} and report what finished and what remains.

### sensitive-screen

A payment card number was seen recently, so screenshots of {app} are paused for 10 minutes while it may still be on screen.
Next: read the app as text instead, or retry the screenshot later.
