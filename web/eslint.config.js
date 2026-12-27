import js from '@eslint/js';
import astro from 'eslint-plugin-astro';
import tseslint from 'typescript-eslint';

export default [
  { ignores: ['dist/', '.astro/', 'node_modules/', 'src/paraglide/'] },
  js.configs.recommended,
  ...tseslint.configs.recommended,
  ...astro.configs.recommended,
  // TypeScript itself reports undefined names (astro check).
  { rules: { 'no-undef': 'off' } },
  {
    files: ['src/**'],
    rules: {
      'no-restricted-syntax': [
        'error',
        ...[
          'JSXText[value=/\\p{L}/u]',
          'JSXAttribute[name.name=/^(title|description|alt|placeholder|aria-label)$/] > Literal[value=/\\p{L}/u]',
          'Literal[value=/[ąćęłńóśźż]/i]',
          'TemplateElement[value.raw=/[ąćęłńóśźż]/i]',
        ].map((selector) => ({ selector, message: 'Put text people see in content/text/web/pl.json.' })),
      ],
    },
  },
];
