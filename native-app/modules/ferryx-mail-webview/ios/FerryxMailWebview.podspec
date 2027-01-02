Pod::Spec.new do |s|
  s.name           = 'FerryxMailWebview'
  s.version        = '1.0.0'
  s.summary        = 'Shows untrusted mail without scripts or network in the Ferryx app'
  s.license        = 'UNLICENSED'
  s.author         = 'Ferryx'
  s.homepage       = 'https://ferryx.dev'
  s.platforms      = { :ios => '16.4' }
  s.swift_version  = '5.9'
  s.source         = { git: '' }
  s.static_framework = true

  s.dependency 'ExpoModulesCore'
  s.frameworks = 'WebKit', 'NaturalLanguage'
  s.weak_frameworks = 'Translation'

  s.source_files = '*.swift'
  # Written by plugin.js.
  s.resource_bundles = { 'FerryxMailWebview' => ['offline.html'] }
  s.pod_target_xcconfig = {
    'DEFINES_MODULE' => 'YES'
  }
end
