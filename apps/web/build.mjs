// Produce the same static tree served directly from public/ in development.
import { cpSync, rmSync } from 'node:fs';

const source = new URL('./public/', import.meta.url);
const output = new URL('./dist/', import.meta.url);
rmSync(output, { recursive: true, force: true });
cpSync(source, output, { recursive: true });
