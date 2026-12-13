import {StrictMode} from 'react';
import {createRoot} from 'react-dom/client';
import {installTauriBridge} from './tauriBridge';
import App from './App';

installTauriBridge();

createRoot(document.getElementById('root')!).render(
  <StrictMode>
    <App />
  </StrictMode>
);
