# Viewer audit and code quality

The viewer has four destinations. **Network map** is the default. **Paths**, **Code quality**, and **Evidence** open tools in the right inspector. Network filters stay on the left, including package and file visibility, node kinds, and connection types. Switching tools preserves their inputs and results. Concrete results can focus the map within the current filters. Node details and the current tool share the inspector.

## Page decisions

| Previous page | Destination | Decision |
| --- | --- | --- |
| Network map | Network map | Keep as the workspace. Packages, source files, and individual symbols need a shared topology and selection model. |
| Request path | Paths | Default path tool. Start from a function and follow recorded calls to a dependent function. |
| Call paths | Paths | Keep as a query for reachability between two selected endpoints. It shares the graph and endpoint actions with Request path. |
| Ordered paths | Paths | Keep as an advanced query. Required visits, exclusions, and matched call and return evidence answer questions that endpoint reachability alone cannot. |
| Entry points and effects | Paths | Keep for discovery. It starts from recorded entry points or modeled effects and helps find relevant endpoints. |
| Value flow | Paths | Keep for source-to-destination influence. A call path alone supplies no evidence that an argument or return value reached its destination. |
| Required guards | Code quality | Keep as a modeled check. It can reuse a shared rule editor and finding presentation with cleanup checks. |
| Failure and cleanup | Code quality | Keep the exit-specific check. Resource state on an error or unwind path is a separate property from whether an operation was guarded. |
| Resources and concurrency | Code quality | Keep the declared resource and actor queries. The result needs lock or resource identity, bounds, and path evidence. |
| Dependency advisories | Evidence | Keep for matching imported advisory data to captured packages and calls. Presence, recorded reachability, and unknown coverage merit distinct labels. |
| Comments and documentation | Evidence | Keep search in the inspector. A match can open Node details, where source context belongs. |
| Performance measurements | Evidence | Keep the import and map overlay. Measurements have run provenance and support comparisons across runs. |
| Compare builds | Evidence | Keep snapshot comparison. Changes in capture configuration or in a model can explain differences in otherwise identical queries. |
| Test candidates | Code quality | Keep as a tool for drafting a regression test from a reviewed finding or query. It requires an explicit expected behavior. |

Request path, Call paths, and Ordered paths are the clearest consolidation opportunity. One path tool could reuse the same From and To controls, with optional ordered waypoints and exclusions. The current implementation groups those tools and preserves their distinct queries and evidence.

Required guards, Failure and cleanup, and Resources and concurrency have guided forms for matching guard arguments, declaring an acquire/release pair, and checking input-driven work or repeated lock acquisitions. The forms build the same versioned requests the analysis engines accept. Value flow uses the same captured function and callsite pickers. Custom checks can load a saved query from the CLI.

Evidence tools open local snapshots and reports through file pickers. Build comparison can use a saved baseline and the current capture. Test candidates can build a scalar example from a source file, an expected result, and a captured call route. Raw query editing belongs in the CLI.

## Automatic findings

The viewer scans each new capture in the background using compiler MIR. The **Scan automatically** switch defaults to on and saves its setting in the browser. Findings appear in Code quality and the navigation shows the count. Each finding lists callsites and source locations and can focus the corresponding nodes and edges on the map.

An **alert** means every recorded route from a function's entry, through recorded jumps and branches, leads to a compiler-identified panic or abort without a normal return. A **warning** flags a reachable panic or abort when the capture does not establish that every route reaches it. Warnings also cover directly resolved recursive groups whose captured normal returns all require re-entering the group. Other recursive groups appear separately for review. The scanner uses workspace code when workspace metadata is present. Cargo test and benchmark targets and compiler test-harness bodies are excluded from automatic findings. The viewer reports how many bodies it skipped and retains those targets in the network map. Captures without development-target metadata remain eligible for review.

In a public Rblock capture of 397 Rust bodies, the scan skipped 76 benchmark bodies and reviewed 321 other bodies. There were zero warnings and zero alerts in scope. For compiler spans that point into the standard library panic macro, the viewer displays the captured workspace function location.

Request path supports sorting destinations by most steps, fewest steps, and destination name. The step count comes from the shortest captured call chain to each destination. The viewer marks chains that require possible calls. A selected destination still shows the recorded call order and its own step count.

## Research and priorities

1. **Missing cleanup on error exits.** Start with explicit acquire/release protocols and check the same resource on modeled error and unwind exits. Follow each callee return to its originating callsite. Reps, Horwitz, and Sagiv show why this matching matters for interprocedural dataflow. Build Graph already records matched continuations and checks modeled cleanup obligations, so a small protocol preset is a practical route to findings that need less manual setup. [Precise Interprocedural Dataflow Analysis via Graph Reachability, POPL 1995](https://www.cs.odu.edu/~cmo/classes/old/cs791sp05/readings/RepsHorwitzSagiv95.pdf)
2. **Repeated locks and conflicting lock order.** Use reachable call chains to find where one acquisition can happen while a guard is held. Review shared lock identity, lock mode, guard lifetime, and actor context before assigning priority. Qin and colleagues' Rust study and Lockbud provide examples with source locations for each acquisition and their connecting call chains. A cycle in the ordinary call graph provides recursion evidence only. [Understanding and Detecting Real-World Safety Issues in Rust, IEEE TSE](https://songlh.github.io/paper/rust-tse.pdf) · [Lockbud research artifact](https://github.com/BurtonQin/lockbud)
3. **Suggested call-pair rules.** Identify repeated protocols in the workspace, show their support and exceptions, then let the maintainer confirm the rule. Verify each apparent deviation against relevant guards, exits, and values before presenting it as a code-quality finding. Engler and colleagues used this pattern to find violations of implicit system conventions. [Bugs as Deviant Behavior, SOSP 2001](https://web.stanford.edu/~engler/deviant-sosp-01.pdf)

Validate a new check with a known bad case, a closely related valid case, and a public repository. Record which findings reviewers confirm, where capture gaps prevent a conclusion, and how often a finding leads to a useful fix. The topology is the starting point for prioritization. The underlying callsites and control-flow evidence are what a maintainer can verify.
