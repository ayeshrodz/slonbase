// The SDK client of the compatibility suite and of the upgrade and import scripts.
import PocketBase from "pocketbase";

export function newClient(url) {
  const pb = new PocketBase(url);
  pb.autoCancellation(false);
  // (from 0.30 the SDK renews a token on a timer, which keeps a script from ending)
  pb.autoAuthRefresh?.(false);
  return pb;
}
