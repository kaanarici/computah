/**
 * Runs work for one key at a time, in the order it was asked for; a failure does not stop the work after it. The
 * runner is the queue's owner: one runner shared by every caller is one queue per key for all of them.
 */
export const serialRunner = () => {
  const tails = new Map<string, Promise<unknown>>();
  return <A>(key: string, work: () => Promise<A>): Promise<A> => {
    const next = (tails.get(key) ?? Promise.resolve()).then(work, work);
    tails.set(
      key,
      next.catch(() => undefined),
    );
    return next;
  };
};
