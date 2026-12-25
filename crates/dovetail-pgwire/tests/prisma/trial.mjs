// Does what a purchasing program does and prints every answer, so that two servers can be compared.
import { PrismaClient, Prisma } from '@prisma/client';
import { PrismaPg } from '@prisma/adapter-pg';

const prisma = new PrismaClient({ adapter: new PrismaPg({ connectionString: process.env.DATABASE_URL }) });
const uuid = n => `00000000-0000-4000-8000-${String(n).padStart(12, '0')}`;
const show = value => JSON.stringify(value, (_, v) => (typeof v === 'bigint' ? `${v}n` : v));
let failed = 0;

async function step(name, work) {
  try {
    console.log(`${name}: ${show(await work())}`);
  } catch (e) {
    if (!e.code) failed++;
    // The names of constraints and columns are part of what programs look at.
    const meta = e.meta?.driverAdapterError?.cause ?? e.meta;
    console.log(`${name}: ERROR ${e.code ?? e.name} ${show(meta ?? {})} ${e.code ? '' : e.message.split('\n').slice(-3).join(' ')}`);
  }
}

const day = d => new Date(`2026-01-${String(d).padStart(2, '0')}T00:00:00Z`);

await step('createMany roles', () => prisma.role.createMany({ data: ['admin', 'buyer', 'viewer'].map(code => ({ code, title: `Rol ${code} ığüşöç` })) }));
await step('createMany users', () =>
  prisma.user.createMany({
    data: Array.from({ length: 50 }, (_, i) => ({ id: uuid(i), email: `user${i}@example.com`, name: `Kullanıcı ${i}`, managerId: i > 4 ? uuid(i % 5) : null, createdAt: day((i % 28) + 1), isActive: i % 7 !== 0 })),
  }));
await step('skipDuplicates', () => prisma.role.createMany({ data: [{ code: 'admin', title: 'x' }, { code: 'new', title: 'y' }], skipDuplicates: true }));
await step('connect m-n', () => prisma.user.update({ where: { id: uuid(1) }, data: { roles: { connect: [{ code: 'admin' }, { code: 'buyer' }] } }, select: { roles: { orderBy: { code: 'asc' } } } }));
await step('connectOrCreate', () => prisma.user.update({ where: { id: uuid(2) }, data: { roles: { connectOrCreate: { where: { code: 'late' }, create: { code: 'late', title: 'Geç' } } } }, include: { roles: true }, omit: { updatedAt: true } }));
await step('disconnect and set', async () => {
  await prisma.user.update({ where: { id: uuid(1) }, data: { roles: { disconnect: { code: 'admin' } } } });
  await prisma.user.update({ where: { id: uuid(3) }, data: { roles: { set: [{ code: 'viewer' }] } } });
  return prisma.role.findMany({ include: { users: { select: { email: true } }, _count: { select: { users: true } } }, orderBy: { code: 'asc' } });
});
await step('suppliers', () =>
  prisma.supplier.createManyAndReturn({
    data: Array.from({ length: 12 }, (_, i) => ({
      taxNo: `TR${1000 + i}`, name: `Tedarikçi ${String.fromCharCode(65 + i)}`, tags: i % 3 ? ['yerli', `t${i}`] : [], rating: i / 3,
      details: i % 4 ? { city: i % 2 ? 'İzmir' : 'Ankara', contact: { phones: ['555', i] }, n: i } : Prisma.DbNull, logo: i === 2 ? Buffer.from([0, 1, 255]) : null,
    })),
  }));
await step('products', () => prisma.product.createMany({ data: Array.from({ length: 200 }, (_, i) => ({ code: `P-${String(i).padStart(4, '0')}`, description: `Ürün ${i} ${i % 2 ? 'Vida' : 'somun'} 100%_`, stock: new Prisma.Decimal(i).div(8) })) }));
await step('prices', () => prisma.price.createMany({ data: Array.from({ length: 600 }, (_, i) => ({ supplierId: (i % 12) + 1, productId: BigInt((i % 200) + 1), validFrom: day(1 + (i % 28)), amount: `${i}.123456` })), skipDuplicates: true }));
await step('nested create', () =>
  prisma.order.create({
    data: { number: 'S-1', requester: { connect: { id: uuid(1) } }, supplier: { connect: { taxNo: 'TR1003' } }, createdAt: day(5), items: { create: [{ line: 1, product: { connect: { id: 1n } }, quantity: '2.5', price: '10.000001' }, { line: 2, product: { connect: { code: 'P-0007' } }, quantity: 3, price: 7 }] } },
    include: { items: { include: { product: true }, orderBy: { line: 'asc' } }, supplier: { select: { name: true, details: true } }, requester: { select: { email: true, manager: { select: { name: true } } } } },
  }));
for (let i = 2; i <= 30; i++) {
  await prisma.order.create({ data: { number: `S-${i}`, status: ['DRAFT', 'WAITING', 'APPROVED', 'REJECTED'][i % 4], requesterId: uuid(i % 9), approverId: i % 4 > 1 ? uuid(40) : null, supplierId: i % 5 ? (i % 12) + 1 : null, createdAt: day(i % 28 + 1), note: i % 3 ? `not ${i}` : null, items: { createMany: { data: Array.from({ length: i % 6 }, (_, l) => ({ line: l + 1, productId: BigInt((i * 7 + l) % 200 + 1), quantity: l + 1, price: i })) } } } });
}

await step('findUnique', () => prisma.product.findUnique({ where: { code: 'P-0010' } }));
await step('findUnique missing', () => prisma.product.findUnique({ where: { code: 'none' } }));
await step('findUniqueOrThrow', () => prisma.product.findUniqueOrThrow({ where: { code: 'none' } }));
await step('batched findUnique', () => Promise.all([1n, 5n, 9n].map(id => prisma.product.findUnique({ where: { id } }).prices({ orderBy: { validFrom: 'asc' }, take: 1 }))));
await step('page', () => prisma.product.findMany({ skip: 20, take: 5, orderBy: [{ stock: 'desc' }, { id: 'asc' }] }));
await step('cursor page', () => prisma.product.findMany({ cursor: { id: 50n }, skip: 1, take: -3, orderBy: { id: 'asc' }, select: { id: true } }));
await step('contains', () => prisma.product.findMany({ where: { description: { contains: '7 vida', mode: 'insensitive' } }, select: { code: true }, orderBy: { code: 'asc' } }));
await step('contains literal', () => prisma.product.count({ where: { description: { contains: '0%_' }, code: { startsWith: 'P-00', not: { endsWith: '5' } } } }));
await step('AND OR NOT in', () => prisma.order.findMany({ where: { OR: [{ status: { in: ['APPROVED', 'REJECTED'] } }, { note: null }], NOT: { supplierId: null }, createdAt: { gte: day(4), lt: day(20) } }, select: { number: true, status: true, note: true }, orderBy: { id: 'asc' } }));
await step('some none every', () => Promise.all([
  prisma.order.findMany({ where: { items: { some: { quantity: { gt: 4 } } } }, select: { number: true }, orderBy: { id: 'asc' } }),
  prisma.order.count({ where: { items: { none: {} } } }),
  prisma.order.count({ where: { items: { every: { quantity: { lte: 2 } } } } }),
]));
await step('through relations', () => prisma.user.findMany({ where: { requested: { some: { supplier: { is: { name: { endsWith: 'D' } } } } }, manager: { isNot: { email: 'user1@example.com' } } }, select: { email: true, _count: { select: { requested: { where: { status: 'APPROVED' } }, team: true } } }, orderBy: { email: 'asc' } }));
await step('order by relation', () => prisma.order.findMany({ orderBy: [{ supplier: { name: 'desc' } }, { items: { _count: 'desc' } }, { id: 'asc' }], take: 8, select: { number: true, supplier: { select: { name: true } }, _count: true } }));
await step('nulls last', () => prisma.order.findMany({ orderBy: [{ note: { sort: 'desc', nulls: 'last' } }], take: 25, select: { note: true } }));
await step('distinct', () => prisma.order.findMany({ distinct: ['status'], orderBy: { status: 'asc' }, select: { status: true } }));
await step('arrays', () => prisma.supplier.findMany({ where: { OR: [{ tags: { has: 't4' } }, { tags: { hasEvery: ['yerli', 't5'] } }, { tags: { isEmpty: true } }] }, select: { id: true, tags: true }, orderBy: { id: 'asc' } }));
await step('array push', () => prisma.supplier.update({ where: { id: 5 }, data: { tags: { push: ['yeni', 'a"b,c'] } }, select: { tags: true } }));
await step('json path', () => prisma.supplier.findMany({ where: { AND: [{ details: { path: ['city'], equals: 'İzmir' } }, { details: { path: ['n'], gt: 2 } }, { details: { path: ['city'], string_contains: 'mir' } }] }, select: { id: true, details: true }, orderBy: { id: 'asc' } }));
await step('json null', () => prisma.supplier.count({ where: { details: { equals: Prisma.DbNull } } }));
await step('bytes', () => prisma.supplier.findFirst({ where: { logo: { not: null } }, select: { id: true, logo: true } }));
await step('aggregate', () => prisma.orderItem.aggregate({ _sum: { quantity: true, price: true }, _avg: { price: true }, _min: { quantity: true }, _max: { price: true }, _count: true }));
await step('groupBy', () => prisma.order.groupBy({ by: ['status', 'supplierId'], _count: { _all: true, note: true }, _max: { createdAt: true }, having: { supplierId: { _count: { gte: 1 } } }, orderBy: [{ status: 'asc' }, { supplierId: 'asc' }], take: 9 }));
await step('groupBy sum', () => prisma.orderItem.groupBy({ by: ['productId'], _sum: { quantity: true }, orderBy: { _sum: { quantity: 'desc' } }, where: { orderId: { lt: 12 } }, take: 3, skip: 1 }).then(rows => rows.map(r => r._sum)));

await step('optimistic lock', () => prisma.order.updateMany({ where: { id: 1, version: 1 }, data: { version: { increment: 1 }, status: 'WAITING' } }));
await step('optimistic lock lost', () => prisma.order.updateMany({ where: { id: 1, version: 1 }, data: { version: { increment: 1 } } }));
await step('arithmetic', () => prisma.product.update({ where: { id: 9n }, data: { stock: { multiply: '1.5' } } }));
await step('updateManyAndReturn', () => prisma.order.updateManyAndReturn({ where: { status: 'REJECTED' }, data: { note: 'kapandı' }, select: { id: true, note: true } }).then(rows => rows.sort((a, b) => a.id - b.id)));
await step('upsert new and old', async () => [
  await prisma.supplier.upsert({ where: { taxNo: 'TR9' }, create: { taxNo: 'TR9', name: 'Yeni' }, update: { name: 'no' } }),
  await prisma.supplier.upsert({ where: { taxNo: 'TR9' }, create: { taxNo: 'TR9', name: 'no' }, update: { name: 'Eski' } }),
]);
await step('nested update', () => prisma.order.update({ where: { number: 'S-1' }, data: { items: { update: { where: { orderId_line: { orderId: 1, line: 1 } }, data: { quantity: { decrement: '0.5' } } }, delete: { orderId_line: { orderId: 1, line: 2 } }, upsert: { where: { orderId_line: { orderId: 1, line: 9 } }, create: { line: 9, productId: 3n, quantity: 1, price: 1 }, update: {} } } }, include: { items: { orderBy: { line: 'asc' } } } }));

await step('unique violation', () => prisma.user.create({ data: { email: 'user1@example.com', name: 'x' } }));
await step('foreign key violation', () => prisma.session.create({ data: { tokenHash: 'x', userId: uuid(999), expiresAt: day(1) } }));
await step('restricted delete', () => prisma.product.delete({ where: { id: 1n } }));
await step('too long', () => prisma.role.create({ data: { code: 'x'.repeat(41), title: 'x' } }));
await step('missing update', () => prisma.order.update({ where: { id: 12345 }, data: { note: 'x' } }));
await step('null violation raw', () => prisma.$executeRaw`INSERT INTO "Role" (code, title) VALUES ('q', NULL)`);
await step('cascade and set null', async () => {
  await prisma.user.create({ data: { id: uuid(100), email: 'gone@example.com', name: 'g', sessions: { create: { tokenHash: 'h'.repeat(64), expiresAt: day(3) } } } });
  await prisma.order.update({ where: { id: 2 }, data: { approverId: uuid(100) } });
  await prisma.user.delete({ where: { id: uuid(100) } });
  return [await prisma.session.count(), await prisma.order.findUnique({ where: { id: 2 }, select: { approverId: true } })];
});

await step('transaction list', () => prisma.$transaction([prisma.order.count(), prisma.role.create({ data: { code: 'tx', title: 't' } }), prisma.role.delete({ where: { code: 'tx' } })]));
await step('interactive rollback', async () => {
  await prisma.$transaction(async tx => {
    await tx.order.deleteMany({ where: { items: { none: {} } } });
    throw new Error('stop');
  }).catch(e => e.message);
  return prisma.order.count();
});
for (const isolationLevel of ['ReadCommitted', 'RepeatableRead', 'Serializable']) {
  await step(`transaction ${isolationLevel}`, () => prisma.$transaction(async tx => {
    const [row] = await tx.$queryRaw`SELECT id, version FROM "Order" WHERE id = ${3} FOR UPDATE`;
    await tx.order.update({ where: { id: row.id }, data: { version: row.version + 1 } });
    return tx.order.findUnique({ where: { id: 3 }, select: { version: true } });
  }, { isolationLevel }));
}
await step('counter with 20 clients', async () => {
  await Promise.all(Array.from({ length: 20 }, () => prisma.$transaction(tx => tx.order.update({ where: { id: 4 }, data: { version: { increment: 1 } } }), { maxWait: 20000, timeout: 20000 })));
  return prisma.order.findUnique({ where: { id: 4 }, select: { version: true } });
});
await step('advisory lock', () => prisma.$transaction(async tx => tx.$queryRaw`SELECT pg_try_advisory_xact_lock(${42n}) AS locked`));

await step('raw types', () => prisma.$queryRaw`SELECT 1::int AS i, 2::bigint AS b, 1.50::numeric AS n, 0.1::float8 AS f, true AS t, 'x' AS s, ${day(3)}::timestamptz AS z, ${'2026-01-02'}::date AS d, '{"a":[1]}'::jsonb AS j, ARRAY[1,2] AS a, ${uuid(3)}::uuid AS u, NULL AS e, '\\x01ff'::bytea AS y, time '10:20:30' AS c`);
await step('raw join', () => prisma.$queryRaw(Prisma.sql`SELECT p.product_code, sum(i.quantity * i.price) AS total, count(*)::int AS n FROM products p JOIN "OrderItem" i ON i."productId" = p.id WHERE p.product_code IN (${Prisma.join(['P-0000', 'P-0014', 'P-0021', 'P-0022'])}) GROUP BY 1 ORDER BY 1`));
await step('raw page with total', () => prisma.$queryRaw`WITH found AS (SELECT o.id, o.number, u.name FROM "Order" o JOIN "User" u ON u.id = o."requesterId" WHERE o.status = ${'APPROVED'}::"OrderStatus") SELECT *, count(*) OVER ()::int AS total FROM found ORDER BY id OFFSET ${1} ROWS FETCH NEXT ${3} ROWS ONLY`);
await step('raw update from', () => prisma.$executeRaw`UPDATE products p SET stock = p.stock + x.q FROM (SELECT "productId", sum(quantity) q FROM "OrderItem" GROUP BY 1) x WHERE x."productId" = p.id`);
await step('raw json rows', () => prisma.$queryRaw`SELECT r->>'code' AS code, (r->>'n')::int AS n FROM jsonb_array_elements(${JSON.stringify([{ code: 'a', n: 1 }, { code: 'b', n: 2 }])}::jsonb) r`);
await step('raw syntax error', () => prisma.$queryRaw`SELECT FROM WHERE`);
await step('raw unknown table', () => prisma.$queryRaw`SELECT * FROM nothing_here`);
await step('raw many statements', () => prisma.$executeRawUnsafe('CREATE TEMP TABLE scratch (x int)'));
await step('updatedAt', async () => {
  const before = Date.now();
  const { updatedAt } = await prisma.user.update({ where: { id: uuid(7) }, data: { name: 'değişti' } });
  return Math.abs(updatedAt.getTime() - before) < 60000;
});
await step('deleteMany', async () => [await prisma.price.deleteMany({ where: { validFrom: { lt: day(10) } } }), await prisma.price.count()]);

console.log(`client errors: ${failed}`);
await prisma.$disconnect();
