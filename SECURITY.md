# Security

## Reporting a vulnerability

Please report vulnerabilities privately through GitHub: open the repository's
**Security** tab and choose **Report a vulnerability**. Do not open a public
issue for a security problem.

## How panallel-core protects you

- **Only you can connect.** On Windows the server's named pipes admit only your
  user account and the system, refuse remote clients, and clients check that the
  pipe they open is served by your own account. On macOS and Linux the sockets
  live in a state folder that only your account can enter.
- **Nothing you type is logged.** Terminal input and output never reach the
  logs, and neither do environment variable values.
- **No network access.** panallel-core listens only on local pipes and sockets.
