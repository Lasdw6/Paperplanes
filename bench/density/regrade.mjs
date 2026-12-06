import { existsSync, readFileSync, readdirSync } from 'node:fs';
import { join } from 'node:path';
import { gunzipSync } from 'node:zlib';
import { assess } from './results.mjs';

const directory = process.argv[2];
if (!directory) throw new Error('Usage: node bench/density/regrade.mjs RAW_REPORT_DIR');

const reports = {};
for (const trial of readdirSync(directory, { withFileTypes: true }).filter((entry) => entry.isDirectory())
  .map((entry) => entry.name).sort()) {
  const filename = ['report.json.gz', 'report.json'].find((file) => existsSync(join(directory, trial, file)));
  if (!filename) continue;
  const bytes = readFileSync(join(directory, trial, filename));
  const report = JSON.parse(filename.endsWith('.gz') ? gunzipSync(bytes) : bytes);
  if (!report.steps) continue;
  reports[`${trial}/${filename}`] = report.steps.map((step) => {
    const cohort = { label: step.label, count: step.count };
    if (!step.reasons) return { ...cohort, held: null, healthy: null, health_reasons: null };
    const healthReasons = assess(step, null, []);
    return { ...cohort, ...step.grades, health_reasons: healthReasons };
  });
}
console.log(JSON.stringify({ reports }, null, 2));
