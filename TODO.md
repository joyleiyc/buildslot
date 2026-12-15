# Roadmap

## Optional scheduling advice from a persistent agent

- [ ] Let the operator select a fixed agent session ID and a launch command with a separate argument list. Support connecting to an existing session and explicitly launching a configured agent when it is unavailable.
- [ ] Implement an [Agent Client Protocol (ACP)](https://agentclientprotocol.com/) connection and a transport interface for other local agent protocols. Detect capabilities before attempting session resume.
- [ ] Ask for a resource estimate or a queue recommendation using redacted build metadata, historical peak memory, current pressure and ticket age. Keep source, arguments, environment values and credentials local by default.
- [ ] Bound response time and validate every suggestion against hard resource limits and owner cancellation. Use the local scheduler on timeouts, disconnects or malformed responses. The advisor must never launch builds, change global policy or release another owner's resources.
- [ ] Compare wait time, completion rate, memory pressure and model cost against local scheduling before enabling the feature by default.

The current release makes all decisions locally. It requires no model, API key or agent session.
