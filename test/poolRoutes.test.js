import { describe, it, expect, beforeAll } from 'vitest';
import { readFileSync } from 'fs';
import { join, dirname } from 'path';
import { fileURLToPath } from 'url';
import { generateArbRoutes, buildGraph } from '../getRoutesForPoolsGeckoBase.cjs';

const __dirname = dirname(fileURLToPath(import.meta.url));

let MOCK_POOLS;

beforeAll(() => {
  MOCK_POOLS = JSON.parse(readFileSync(join(__dirname, 'fixtures/mock-pools.json'), 'utf8'));
});

describe('Mock pools — покриеност на DEX', () => {
  it('треба да има барем 1 pool од секој DEX', () => {
    const dexes = new Set(MOCK_POOLS.map(p => p.dexId));
    expect(dexes.has('uniswap-v3-base')).toBe(true);
    expect(dexes.has('uniswap-v4-base')).toBe(true);
    expect(dexes.has('aerodrome-slipstream-3')).toBe(true);
    expect(dexes.has('aerodrome-slipstream')).toBe(true);
    expect(dexes.has('pancakeswap-v3-base')).toBe(true);
    expect(dexes.size).toBe(5);
  });

  it('секој pool треба да има валидни token0, token1, fee, dec0, dec1', () => {
    for (const p of MOCK_POOLS) {
      // V3 pool = address (40 hex), V4 pool = bytes32 poolId (64 hex)
      if (p.stateChainAdapter === 'v4_poolmanager') {
        expect(p.pool).toMatch(/^0x[0-9a-fA-F]{64}$/);  // bytes32 poolId
      } else {
        expect(p.pool).toMatch(/^0x[0-9a-fA-F]{40}$/);  // address
      }
      expect(p.token0).toMatch(/^0x[0-9a-fA-F]{40}$/);
      expect(p.token1).toMatch(/^0x[0-9a-fA-F]{40}$/);
      expect(typeof p.fee).toBe('number');
      expect(typeof p.dec0).toBe('number');
      expect(typeof p.dec1).toBe('number');
    }
  });
});

describe('buildGraph', () => {
  it('треба да врати Map со сите токени како клучеви', () => {
    const graph = buildGraph(MOCK_POOLS);
    expect(graph).toBeInstanceOf(Map);
    expect(graph.has('0x4200000000000000000000000000000000000006')).toBe(true); // WETH
    expect(graph.has('0x833589fcd6edb6e08f4c7c32d4f71b54bda02913')).toBe(true); // USDC
    expect(graph.has('0xcbb7c0000ab88b473b1f5afd9ef808440eed33bf')).toBe(true); // cbBTC
  });

  it('секој токен треба да има барем 1 pool', () => {
    const graph = buildGraph(MOCK_POOLS);
    for (const [token, pools] of graph) {
      expect(pools.length).toBeGreaterThan(0);
    }
  });
});

describe('generateArbRoutes', () => {
  it('треба да генерира барем 1 рута со овие pool-ови', () => {
    const routes = generateArbRoutes(MOCK_POOLS, 5, 2);
    expect(routes.length).toBeGreaterThan(0);
  });

  it('сите рути треба да започнуваат и завршуваат со WETH', () => {
    const routes = generateArbRoutes(MOCK_POOLS, 5, 2);
    const WETH = '0x4200000000000000000000000000000000000006';
    for (const route of routes) {
      expect(route.tokens[0].toLowerCase()).toBe(WETH);
      expect(route.tokens[route.tokens.length - 1].toLowerCase()).toBe(WETH);
    }
  });

  it('секоја рута треба да има барем 2 hops', () => {
    const routes = generateArbRoutes(MOCK_POOLS, 5, 2);
    for (const route of routes) {
      expect(route.hops).toBeGreaterThanOrEqual(2);
      expect(route.hops).toBeLessThanOrEqual(5);
    }
  });

  it('треба да има рути со 2 hops (најмалку)', () => {
    const routes = generateArbRoutes(MOCK_POOLS, 5, 2);
    const twoHop = routes.filter(r => r.hops === 2);
    expect(twoHop.length).toBeGreaterThan(0);
  });

  it('треба да има рути со 3 hops (со WETH → X → Y → WETH)', () => {
    const routes = generateArbRoutes(MOCK_POOLS, 5, 2);
    const threeHop = routes.filter(r => r.hops === 3);
    expect(threeHop.length).toBeGreaterThan(0);
  });

  it('не треба да има дупликати', () => {
    const routes = generateArbRoutes(MOCK_POOLS, 5, 2);
    const sigs = routes.map(r => r.pools.map(p => p.pool).join('→'));
    const uniqueSigs = new Set(sigs);
    expect(uniqueSigs.size).toBe(sigs.length);
  });
});
