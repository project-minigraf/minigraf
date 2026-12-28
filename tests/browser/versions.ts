// Checked against wasm-bindgen's generated declarations by wasm.yml.
import type { BrowserCursor, BrowserWriteTransaction } from '../../target/browser-types/minigraf';

type Exact<A, B> = (<T>() => T extends A ? 1 : 2) extends (<T>() => T extends B ? 1 : 2) ? true : false;

const read: Exact<BrowserCursor['snapshotVersion'], () => bigint> = true;
const written: Exact<BrowserWriteTransaction['commitWithVersion'], () => Promise<bigint | undefined>> = true;
void read;
void written;

declare const cursor: BrowserCursor;
declare const tx: BrowserWriteTransaction;
export async function includesCommit(): Promise<boolean> {
    const version = await tx.commitWithVersion();
    // @ts-expect-error A commit that recorded no facts has no version.
    cursor.snapshotVersion() >= version;
    return version === undefined || cursor.snapshotVersion() >= version;
}
