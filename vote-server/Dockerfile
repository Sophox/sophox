FROM node:22-alpine
LABEL maintainer='Yuri Astrakhan <YuriAstrakhan@gmail.com>'

WORKDIR /app

COPY package*.json ./

RUN npm install --omit=dev --no-progress && \
    npm cache clean --force

COPY . .

EXPOSE 9979
CMD [ "node", "server.js" ]
