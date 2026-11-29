const expectedName = "mounted final Read rejects overtaken same-generation snapshots";
const expectedCounts = { tests: 1, passed: 1, failed: 0, cancelled: 0, skipped: 0, todo: 0 };

export default async function* report(source) {
  let completed = 0;
  let passed = 0;
  let summary;
  let failed = false;
  for await (const { type, data } of source) {
    if (type === "test:complete" && data.details.type === "test" && data.name === expectedName) {
      completed++;
      if (data.details.passed === true && data.skip === undefined && data.todo === undefined) passed++;
    }
    if (type === "test:summary" && data.file === undefined) summary = data;
    if (type === "test:fail" || type === "test:interrupted") {
      failed = true;
      yield `${type}: ${data.name ?? expectedName}\n${data.details?.error?.stack ?? ""}\n`;
    }
  }

  if (failed || completed !== 1 || passed !== 1 || summary?.success !== true
    || !Object.entries(expectedCounts).every(([key, count]) => summary.counts[key] === count)) {
    process.exitCode ||= 1;
    yield `Rejected ${expectedName}: ${JSON.stringify({ completed, passed, failed, success: summary?.success, counts: summary?.counts })}\n`;
    return;
  }

  yield `${expectedName}: ${JSON.stringify(expectedCounts)}\n`;
}
