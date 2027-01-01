# Train Status documentation

## Find an answer

| Question                                              | Read                                                                                        |
| ----------------------------------------------------- | ------------------------------------------------------------------------------------------- |
| Where does a sample live?                             | [File tree and indexes](architecture/storage.md#find-the-files)                             |
| When does a run leave memory or move to cold storage? | [Retention and handoff](architecture/storage.md#what-moves-and-when)                        |
| What does `?at=` mean?                                | [Worked time window](architecture/storage.md#read-a-historical-window)                      |
| What happens after a crash?                           | [Recovery boundaries and backup](architecture/storage.md#restart-and-failure-boundaries)    |
| Which module owns this endpoint?                      | [Backend modules](architecture/backend.md) and [API reference](architecture/backend.md#api) |
| Why did a route refresh or show a warning?            | [Frontend loading, freshness and offline behavior](architecture/frontend.md)                |
| How does a vehicle move on the map?                   | [Trajectories, geometry and motion limits](architecture/trajectories.md)                    |
| How can I replay a provider response?                 | [Capture, replay and benchmarks](capture-and-benchmarks.md)                                 |
| How are logs, spans and metrics exported?             | [Telemetry and metrics](telemetry.md)                                                       |

## Run and change the system

- [Local setup and hosting](../README.md#self-hosting) · [Backend settings](../backend/README.md#config) · [Frontend settings](../frontend/README.md#config)
- [Backend tests](../backend/TESTING.md) · [Frontend tests](../frontend/TESTING.md) · [Capture, replay and benchmarks](capture-and-benchmarks.md) · [Telemetry](telemetry.md)
- [Design system](../DESIGN.md) · [Repository instructions](../AGENTS.md)

Keep architecture pages current alongside code changes.
