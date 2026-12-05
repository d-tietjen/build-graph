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

## Automatic recursion review

The first model-free check uses compiler MIR already present in the capture. It finds strongly connected groups of directly resolved calls reachable from a procedure's entry through normal control flow. It gives priority to groups where every member has a recorded normal-return continuation and every structural route to that return goes through a call back into the group. A finding lists the captured callsites with source locations and can focus the corresponding nodes and edges on the map.

The check omits possible dispatch, opaque callees, and unwind paths. A visible alternate return may be infeasible for particular arguments. The review cannot establish runtime stack depth, termination, or whether a recursive group is reached in production. With workspace metadata, results include groups with a workspace member. Older captures use all directly resolved groups.

In a public Rblock capture of 397 Rust bodies, the review found zero workspace-linked groups. A separate compiled fixture yielded two groups. The viewer prioritized mutual recursion with no alternate normal return and listed self-recursion with a base case as context. Both captures exercised the same inspector and map.

## Research and priorities

1. **Missing cleanup on error exits.** Start with explicit acquire/release protocols and check the same resource on modeled error and unwind exits. Follow each callee return to its originating callsite. Reps, Horwitz, and Sagiv show why this matching matters for interprocedural dataflow. Build Graph already records matched continuations and checks modeled cleanup obligations, so a small protocol preset is a practical route to findings that need less manual setup. [Precise Interprocedural Dataflow Analysis via Graph Reachability, POPL 1995](https://www.cs.odu.edu/~cmo/classes/old/cs791sp05/readings/RepsHorwitzSagiv95.pdf)
2. **Repeated locks and conflicting lock order.** Use reachable call chains to find where one acquisition can happen while a guard is held. Review shared lock identity, lock mode, guard lifetime, and actor context before assigning priority. Qin and colleagues' Rust study and Lockbud provide examples with source locations for each acquisition and their connecting call chains. A cycle in the ordinary call graph provides recursion evidence only. [Understanding and Detecting Real-World Safety Issues in Rust, IEEE TSE](https://songlh.github.io/paper/rust-tse.pdf) · [Lockbud research artifact](https://github.com/BurtonQin/lockbud)
3. **Suggested call-pair rules.** Identify repeated protocols in the workspace, show their support and exceptions, then let the maintainer confirm the rule. Verify each apparent deviation against relevant guards, exits, and values before presenting it as a code-quality finding. Engler and colleagues used this pattern to find violations of implicit system conventions. [Bugs as Deviant Behavior, SOSP 2001](https://web.stanford.edu/~engler/deviant-sosp-01.pdf)

Validate a new check with a known bad case, a closely related valid case, and a public repository. Record which findings reviewers confirm, where capture gaps prevent a conclusion, and how often a finding leads to a useful fix. The topology is the starting point for prioritization. The underlying callsites and control-flow evidence are what a maintainer can verify.
