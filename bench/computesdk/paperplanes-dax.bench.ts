import { config as upstreamConfig, task as upstreamTask } from './dax.bench.ts';
import { evidenceConfig, evidenceTask, preflightNodeLogging } from './evidence.ts';

export { beforeExit } from './dax.bench.ts';

await preflightNodeLogging();
export const config = evidenceConfig(upstreamConfig, new URL('../../results/sandbox-dax/latest.json', import.meta.url));
export const task = evidenceTask('dax', upstreamTask);
