import { get, put } from './client'
import type { AppConfig } from './types'

export const getConfig = () => get<AppConfig>('/v1/configuration')
export const saveConfig = (config: AppConfig) => put<AppConfig>('/v1/configuration', config)
