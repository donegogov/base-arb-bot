import { defineConfig } from 'vitest/config';

export default defineConfig({
  test: {
    exclude: [
      'node_modules/**',
      'arb-router/**',
      'arb-contract/**',
      'dist/**',
    ],
    include: ['test/**/*.test.js'],
  },
});
