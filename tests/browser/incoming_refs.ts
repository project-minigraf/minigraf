// Checked against wasm-bindgen's generated declarations by wasm.yml.
import type { BrowserWriteTransaction, IncomingRefs } from '../../target/browser-types/minigraf';

declare const tx: BrowserWriteTransaction;
const result: IncomingRefs = tx.incomingRefs('abcdef01-2345-6789-abcd-ef0123456789', 10, 100);
const records: number = result.recordsExamined;
if (result.status === 'complete') {
    const links: Array<{ source: string; attribute: string }> = result.links;
    // @ts-expect-error Complete results have no exhausted budget.
    result.budget;
    void links;
} else {
    const budget: 'links' | 'records' = result.budget;
    // @ts-expect-error Exhausted results never contain partial links.
    result.links;
    void budget;
}
// @ts-expect-error Both numeric budgets are required.
tx.incomingRefs('abcdef01-2345-6789-abcd-ef0123456789', 10);
// @ts-expect-error Budgets are numbers, without string coercion.
tx.incomingRefs('abcdef01-2345-6789-abcd-ef0123456789', '10', 100);
const rolledBack: void = tx.rollback();
void records;
void rolledBack;

const typedQuery: string = tx.executeWith('(query [:find ?e :where [?e :a $value]])', { value: 1 });
const noBindings: string = tx.executeWith('(query [:find ?v :where [?e :a ?v]])');
const nullBindings: string = tx.executeWith('(query [:find ?v :where [?e :a ?v]])', null);
const typedUpdate: string = tx.executeWith(
    '(update [:where [?e :task/status :draft] :retract [[?e :task/status :draft]] :assert [[?e $attribute $status]] :max-work $work :max-writes $writes])',
    { attribute: { type: 'keyword', value: ':task/status' }, status: { type: 'keyword', value: ':done' }, work: 100, writes: 4 },
);
// @ts-expect-error Bindings are an object, null or undefined.
tx.executeWith('(query [:find ?v :where [?e :a ?v]])', 1);
void typedQuery;
void noBindings;
void nullBindings;
void typedUpdate;
