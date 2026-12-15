import { useQuery } from '@tanstack/react-query'
import { readServiceOverview } from '../bridge'

/** Live status of the privileged background service, polled while the app runs. */
export function useServiceOverview(enabled = true) {
  return useQuery({
    queryKey: ['service-overview'],
    queryFn: readServiceOverview,
    enabled,
    retry: false,
    refetchOnWindowFocus: false,
    refetchInterval: query => (query.state.data?.available ? 5000 : 15000),
  })
}
