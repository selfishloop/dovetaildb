#!/bin/bash
# Runs the trial with one server. Usage: DATABASE_URL=… run.sh <folder for the results>
# The folder of this script needs `npm install` first. The database must be empty.
R=$1; mkdir -p "$R"; cd "$(dirname "$0")" || exit 1
export PRISMA_HIDE_UPDATE_MESSAGE=1 NO_COLOR=1 CI=
step() { local name=$1; shift; timeout 90 "$@" > "$R/$name.txt" 2>&1 < /dev/null; echo "$name: exit $?"; }
rm -rf prisma/migrations
# `migrate dev` wants a terminal.
step 1_migrate_dev script -qec "npx prisma migrate dev --name init" /dev/null
step 2_status npx prisma migrate status
step 3_generate npx prisma generate
step 4_trial node trial.mjs
# A later version of the program: new columns, another type, a new label, an index less.
sed -e 's/  REJECTED$/  REJECTED\n  CANCELED/' -e 's/  title String$/  title String @db.VarChar(200)\n  level Int @default(0)/' \
  -e 's/  note        String?     @db.Text/  remark      String?     @db.Text\n  total       Decimal?    @db.Decimal(18, 2)/' -e '/@@index(\[name\])/d' \
  prisma/schema.prisma > prisma/next.prisma
export TRIAL_SCHEMA=prisma/next.prisma
mkdir -p prisma/migrations/99990101000000_next
step 5_next_migration npx prisma migrate diff --from-config-datasource --to-schema prisma/next.prisma --script -o prisma/migrations/99990101000000_next/migration.sql
step 6_deploy npx prisma migrate deploy
step 7_no_difference npx prisma migrate diff --from-config-datasource --to-schema prisma/next.prisma --exit-code
step 8_pull npx prisma db pull --print
step 9_push npx prisma db push --accept-data-loss
unset TRIAL_SCHEMA
cp -r prisma/migrations "$R/" 2>/dev/null
