# Review evaluation

[auto-ai-router.json](auto-ai-router.json) lists 43 closed PRs. Each case links
to a Qodo code review that names the exact head recorded in the corpus. Where
available, the case also links to separate inline comments for inspection.
Use the linked comments to assign stable IDs to the findings and record the
IDs that maintainers accepted. An empty `accepted_findings` array represents
a reviewed case with zero accepted findings. Leave it `null` pending manual
annotation.

Run each revision of the model or prompt against the same corpus. Use a
separate output directory per version. Pass `--verify-findings` to measure a
second independent pass, and use the same inputs for both conditions.

```sh
pr_agent --no-publish --pr_url "$pr_url" --review-head "$head_sha" \
  --json-output "$artifact" review
```

This runs a full review, bypasses published state and does not write to the
host. Use a read credential. Preserve failures and timeouts in the output
set. The head guard prevents a moved PR from silently changing the benchmark.

Create a run manifest next to the artifacts. The `findings` array follows the
artifact order. Set `extra` only for findings rejected by manual assessment.
A valid finding that Qodo missed has `extra: false` and an empty reference
list. Use `findings: null` for an unannotated or failed review.

```json
{
  "version": "model-a/prompt-v2/verified",
  "cases": {
    "482": {
      "artifact": "482.json",
      "findings": [
        {"accepted_qodo": ["qodo-comment-7657151750-1"], "extra": false},
        {"accepted_qodo": [], "extra": true}
      ]
    }
  }
}
```

```sh
pr_agent evaluate-review benchmarks/auto-ai-router.json runs/model-a/run.json
```

The report counts unique accepted Qodo findings matched by the review and
manually rejected findings. It also reports missing annotations, failed
cases, duration, tokens, and model-reported cost when available. Compare the
same annotated cases across versions. In a failed run, known accepted
findings count as missed.
