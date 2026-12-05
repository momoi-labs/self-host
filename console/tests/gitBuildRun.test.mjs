import assert from "node:assert/strict";
import { test } from "node:test";
import { runStages, shownStage } from "../src/lib/platformEvents.ts";

const base = { id: "task-1", action: "configure", occurredAt: "2026-12-05T10:00:00Z", startedAt: "2026-12-05T10:00:01Z", description: "Action failed.", subject: { kind: "application", id: "app", name: "app" } };
const stage = (id, status, output = []) => ({ id, label: id, status, startedAt: "2026-12-05T10:00:01Z", finishedAt: status === "running" ? null : "2026-12-05T10:00:09Z", output });

test("a failed build shows its failed stage until the Operator picks another", () => {
  const event = { ...base, status: "failed", progress: { stages: [stage("checkout", "completed"), stage("build", "failed", ['ERROR: failed to solve: "/.git": not found'])] } };
  const stages = runStages(event, "Build and deploy");
  assert.deepEqual(stages.map((s) => s.id), ["checkout", "build"]);
  assert.equal(shownStage(stages, null).id, "build");
  assert.equal(shownStage(stages, "checkout").id, "checkout");
  assert.equal(shownStage(stages, "gone").id, "build");
});

test("a running build follows its running stage, a finished one shows the last", () => {
  const running = { ...base, status: "running", progress: { stages: [stage("checkout", "completed"), stage("build-web", "running")] } };
  assert.equal(shownStage(runStages(running, "Build and deploy"), null).id, "build-web");
  const done = { ...base, status: "completed", progress: { stages: [stage("checkout", "completed"), stage("build", "completed"), stage("deploy", "completed")] } };
  assert.equal(shownStage(runStages(done, "Build and deploy"), null).id, "deploy");
});

test("a failure outside every stage gets a stage of its own", () => {
  const error = { error: "web port must be nonzero", caused_by: [] };
  const event = { ...base, status: "failed", finishedAt: "2026-12-05T10:00:10Z", error, progress: { stages: [stage("checkout", "completed"), stage("build", "completed")] } };
  const stages = runStages(event, "Build and deploy");
  assert.equal(stages.length, 3);
  assert.equal(shownStage(stages, null).error, error);
});

test("a Task without stages is one stage with its description and error", () => {
  const error = { error: "Git build runtime refused the candidate", caused_by: [] };
  const [only, ...rest] = runStages({ ...base, status: "failed", error }, "Build and deploy");
  assert.equal(rest.length, 0);
  assert.equal(only.label, "Build and deploy");
  assert.deepEqual(only.output, ["Action failed."]);
  assert.equal(only.error, error);
  assert.equal(runStages({ ...base, status: "pending" }, "Build and deploy")[0].status, "pending");
});
