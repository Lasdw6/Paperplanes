import { config as upstreamConfig, task as upstreamTask } from './dax.bench.ts';
import { checkNodeLogging, evidenceConfig, evidenceTask } from './evidence.ts';

export { beforeExit } from './dax.bench.ts';

await checkNodeLogging();
export const config = evidenceConfig(upstreamConfig, new URL('../../results/sandbox-dax/latest.json', import.meta.url));
export const task = evidenceTask('dax', upstreamTask);
