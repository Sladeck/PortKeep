# Known gaps

- Windows: code paths exist (cmd.exe, CREATE_NEW_PROCESS_GROUP, taskkill /T) but are
  not tested yet. Children that outlive their parent need a Job Object.
- Desktop app: tested on macOS only. Releases include Windows and Linux, but
  those are untested; on Linux the tray needs a desktop with tray support.
- Processes left by an earlier PortKeep that was killed with SIGKILL are stopped at the
  next launch, not adopted, so they restart (after a short gap) rather than carry on.
  On Windows they are not tracked yet.
- A detached grandchild whose parent already exited cannot be traced back and survives.
- Uptime of a container started outside PortKeep counts from when PortKeep first saw it.
- **Add** finds listening servers through `lsof`, so not on Windows yet, and not
  one on a port below 1024 or from 49152 up. A server added with the command it was
  started with (when detection finds nothing on its port) may name its
  interpreter by full path; it is marked as a guess.
- The app shows one `ready` check, and writes one: a service with several (say `http` and
  `log`) keeps them until you change **Ready when** there. `include`, and turning a process
  into a Docker or Compose service, are for the file.
- Memory: what a service used when it last ran is kept in memory only, so after a
  relaunch the first start of each service cannot make room for it in advance (the
  next sample does). Process memory is not measured on Windows yet. A request that
  opens and closes its connection between two 2-second samples is not seen as use.
