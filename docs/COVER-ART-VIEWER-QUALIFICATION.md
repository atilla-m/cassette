# Cover-art viewer qualification

Feature branch: `feature/cover-art-viewer` (viewer and close fix through `8954791bf83331ca85287b6a8c8ad43885418d4b`).

- **Manual check (2026-09-25).** The cover viewer passed the overall check after the close-path fix, including a recheck with the square-cover fixture. Individual close methods and accessibility behaviors require separate results.
- **Native diagnostic.** Three cycles of opening the viewer, clicking **Close**, and navigating passed in the isolated app. The viewer closed and navigation responded immediately in each cycle.
- **Build and CI.** `npm run check` passed with zero errors or warnings. The production frontend build, unsigned native build, launcher and fixture hash checks, and Linux and Windows CI on `8954791bf83331ca85287b6a8c8ad43885418d4b` also passed. The run skipped 13 real-media tests.

Launch the isolated fixture with `src-tauri/target/diagnostics/cover-art-viewer/launch.sh` from the repository root. It uses a separate test library and native app with labeled wide (1600×900), tall (900×1400), and square (1200×1200) covers.
