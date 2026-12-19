# Inspect a pipeline before spending a provider call

A maintainer needs to see what a provider would receive before allowing
a workflow to start. They also need a way to identify the CLI used in a run.

## v0.12.0

Show a provider-specific dry run and the run history command in long help.
Support `ccswarm pipeline --version` without executing a pipeline. Verify
the version query with no provider configured.

## Next

Compare the preview with the recorded stage inputs of a controlled workflow.
Cover an empty facet and a local override. Explain differences without
printing secrets. Require explicit operator action before replaying a stage.
