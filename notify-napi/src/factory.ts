import { createWatchers, type NotifyBindings, type WatcherApi } from './watcher-factory.js'

/** Create the watcher API using an addon's native bindings. */
export function createWatcherApi(binding: NotifyBindings): WatcherApi {
  return createWatchers(binding)
}

export type {
  Ignored,
  NotifyBindings,
  Watcher,
  WatcherApi,
  WatcherEvent,
  WatcherEventName,
  WatcherOptions,
  WatchMatcher,
} from './watcher-factory.js'
