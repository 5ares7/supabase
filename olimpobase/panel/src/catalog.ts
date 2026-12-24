import { id, lit, sql } from './api'

export interface TableInfo {
  schema: string
  name: string
  kind: 'r' | 'p' | 'v' | 'm' | 'f'
  rls: boolean
  rows: number
  comment: string | null
  anon: boolean
  authenticated: boolean
}
export interface ColumnInfo {
  name: string
  type: string
  nullable: boolean
  default: string | null
  identity: boolean
  generated: boolean
  primary: boolean
  references: string | null
  values: string[] | null
}

export const INTERNAL = ['auth', 'storage', 'realtime', 'olimpo', 'vault', 'cron', 'net', 'pgmq', 'supabase_functions', 'extensions', 'graphql', 'graphql_public']
export const editable = (table: TableInfo) => table.kind === 'r' || table.kind === 'p'

export const schemas = () =>
  sql<{ name: string }>(`select nspname as name from pg_namespace
    where nspname !~ '^pg_' and nspname <> 'information_schema' order by nspname <> 'public', nspname`).then((rows) => rows.map((r) => r.name))

export const tables = (schema: string) =>
  sql<TableInfo>(
    `select n.nspname as schema, c.relname as name, c.relkind as kind, c.relrowsecurity as rls,
       greatest(c.reltuples, 0)::bigint as rows, obj_description(c.oid, 'pg_class') as comment,
       has_table_privilege('anon', c.oid, 'select') as anon,
       has_table_privilege('authenticated', c.oid, 'select') as authenticated
     from pg_class c join pg_namespace n on n.oid = c.relnamespace
     where n.nspname = $1 and c.relkind in ('r','p','v','m','f') and not c.relispartition order by c.relname`,
    [schema],
  )

export const columns = (schema: string, table: string) =>
  sql<ColumnInfo>(
    `select a.attname as name, format_type(a.atttypid, a.atttypmod) as type, not a.attnotnull as nullable,
       pg_get_expr(d.adbin, d.adrelid) as default, a.attidentity <> '' as identity, a.attgenerated <> '' as generated,
       coalesce(a.attnum = any (pk.conkey), false) as primary,
       (select fk.confrelid::regclass::text || '.' || fa.attname from pg_constraint fk
          join pg_attribute fa on fa.attrelid = fk.confrelid and fa.attnum = fk.confkey[1]
          where fk.conrelid = a.attrelid and fk.contype = 'f' and fk.conkey = array[a.attnum] limit 1) as references,
       (select json_agg(e.enumlabel order by e.enumsortorder) from pg_enum e where e.enumtypid = a.atttypid) as values
     from pg_attribute a
     left join pg_attrdef d on d.adrelid = a.attrelid and d.adnum = a.attnum
     left join pg_constraint pk on pk.conrelid = a.attrelid and pk.contype = 'p'
     where a.attrelid = ${lit(`${id(schema)}.${id(table)}`)}::regclass and a.attnum > 0 and not a.attisdropped
     order by a.attnum`,
  )

/** Types offered when creating columns; any other can be typed. */
export const TYPES = [
  'bigint', 'integer', 'numeric', 'double precision', 'text', 'boolean', 'uuid', 'timestamptz', 'date', 'time', 'jsonb', 'text[]', 'bytea',
]

export type Access = 'none' | 'signed' | 'read' | 'all'
/** Statements that set who reaches a table through the API. */
export function access(table: string, level: Access): string {
  const revoke = `revoke all on ${table} from anon, authenticated;`
  const write = `grant select, insert, update, delete on ${table} to`
  return {
    none: revoke,
    signed: `${revoke} ${write} authenticated;`,
    read: `${revoke} ${write} authenticated; grant select on ${table} to anon;`,
    all: `${revoke} ${write} anon, authenticated;`,
  }[level]
}
