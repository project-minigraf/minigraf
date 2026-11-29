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
